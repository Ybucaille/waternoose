//! Batches 3-4 of step 5.4: draws, `Clear`, `Resolve`, tiling. One command buffer per frame (begun at
//! the first call after a `Swap`, submitted by `present`), dynamic rendering into the images of the
//! current surfaces, a host-visible ring for vertices, indices, constants and texture uploads.
//! Layouts are tracked per image and every change is a full barrier: correctness first.

use crate::edram::{Edram, View, Writer};
use crate::bind::State;
use crate::layout;
use crate::shaders::VertexAttr;
use crate::decode::{self, Address, Filter, Shadows, TextureFetch, VertexElement};
use crate::res::Kind;
use crate::swap::{self, swap_copy};
use crate::tiling;
use crate::texcache::{self, CpuTex, TexCache};
use crate::geom::{self, FxMap, GeomCache};
use crate::mirror::Mirrors;
use crate::vk::Gpu;
use ash::vk;
use runtime::{mem, watch};
use std::collections::HashMap;

/// Image keys that are not guest objects.
const TILE_COLOUR: u32 = 0xFFFF_0001;
const TILE_DEPTH: u32 = 0xFFFF_0002;
const DUMMY: u32 = 0xFFFF_0003;
/// A 1x1x1 white volume bound where a shader samples a 3D texture and the guest's is missing or not 3D.
const DUMMY_3D: u32 = 0xFFFF_0004;
/// A 6-face white cube map, likewise for cube samplers.
const DUMMY_CUBE: u32 = 0xFFFF_0005;
/// Tile colour images of render targets 1..3 (`TILE_COLOUR_N + i`).
const TILE_COLOUR_N: u32 = 0xFFFF_0010;
/// Single-sample copy of a multisampled source, the intermediate of a Resolve that converts formats.
const RESOLVE_TMP: u32 = 0xFFFF_0007;
/// R8 copy of a colour surface's red channel, the intermediate of the EDRAM colour -> stencil report.
const ALIAS_TMP: u32 = 0xFFFF_0006;
/// First key of the stencil images attached to depth resolve targets (`Renderer::depth_resolved`).
const STENCIL_ALIAS_BASE: u32 = 0xFFFF_1000;

const RING_SIZE: usize = 64 << 20;
const MAX_SETS: u32 = 4096;
const UBO_SIZE: usize = 4096;
/// Boolean constants (8 words) and loop constants (32 words) of both stages, copied from the device as is.
const BOOL_LOOP_SIZE: usize = 160;
/// The whole `BoolLoopConstants` block: those, then one sampling word per texture slot (`xenos::glsl::TEXTURE_WORDS_BASE`).
/// Constants block: the loop and boolean words, the 16 per-slot sampling words, the screen-space transform, then one `uvec4` per indexed vertex fetch
/// and the vertex bias (`xenos::glsl::INDEXED_WORDS_BASE`).
const BL_BLOCK_SIZE: usize = BOOL_LOOP_SIZE + 16 * 5 + 16 * (xenos::glsl::MAX_INDEXED_FETCHES as usize + 1);
/// Most bytes of a vertex stream copied for the fetches that index it with a computed register.
const INDEXED_STREAM_CAP: usize = 1 << 20;

/// Exponent bias of a `Resolve` (`D3DRESOLVE_EXPONENTBIAS`: bits 26-31 of its flags, signed). Far Cry 3 stores its
/// HDR scene with -5 and samples it with +2.
fn resolve_exponent(flags: u32) -> i32 {
    flags as i32 >> 26
}

/// What is known about CPU reads of a Resolve destination: its memory is written back only when the CPU reads it.
#[derive(Clone, Copy, Debug)]
enum CpuReader {
    /// Watched since this many resolves.
    Watched(u32),
    Reads,
    Ignores,
}

/// Resolves of a destination during which its memory is watched; unread by then, it is left alone for good.
const CPU_WATCH_RESOLVES: u32 = 120;

/// What the draw bound, for [`edram_alias`].
struct AliasState {
    colours: usize,
    rgba8: bool,
    color_info: u32,
    depth_info: u32,
    /// A depth surface is bound and not shared with a tile.
    depth: bool,
    z_test: bool,
    z_write: bool,
    stencil: bool,
    /// `RB_COLOR_MASK` nibble of the first target.
    mask: u32,
}

/// Far Cry 3 draws into a colour surface whose EDRAM base is the depth surface's: red lands in the stencil byte, green to
/// alpha in the 24 depth bits. `Some(false)` when only red is written (stencil alone), `Some(true)` when all four are
/// (stencil and depth).
fn edram_alias(s: &AliasState) -> Option<bool> {
    let same_base = s.color_info & 0xFFF == s.depth_info & 0xFFF;
    if s.colours != 1 || !s.rgba8 || !s.depth || !same_base || s.z_test || s.z_write || s.stencil {
        return None;
    }
    match s.mask & 0xF {
        0x1 => Some(false),
        0xF => Some(true),
        _ => None,
    }
}

/// The two 40-pixel halves of each 80-pixel EDRAM tile are swapped in a depth surface relative to a colour one (single
/// sample), so the game draws its colour alias as 40-pixel strips already swapped. The `(from, to, width)` strips that
/// put a `w` pixels wide colour surface back in the depth surface's order.
fn edram_half_tiles(w: u32) -> Vec<(u32, u32, u32)> {
    (0..w.div_ceil(40)).map(|i| (i * 40, (i ^ 1) * 40)).filter(|&(_, to)| to < w).map(|(from, to)| (from, to, 40.min(w - from).min(w - to))).collect()
}

/// A `D3DCOLOR` (ARGB) as RGBA floats.
pub(crate) fn d3dcolor(colour: u32) -> [f32; 4] {
    let ch = |s: u32| ((colour >> s) & 0xFF) as f32 / 255.0;
    [ch(16), ch(8), ch(0), ch(24)]
}

fn vkerr(e: vk::Result) -> String {
    format!("{e:?}")
}

/// The colour attachments of a rendering instance: image keys of render targets 0..n.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cols {
    k: [u32; 4],
    n: usize,
}

impl Cols {
    fn one(k: u32) -> Cols {
        Cols { k: [k, 0, 0, 0], n: 1 }
    }
    fn keys(&self) -> &[u32] {
        &self.k[..self.n]
    }
}

/// A full-target clear folded into the load ops of the rendering instance it opens: colour (all attachments),
/// depth and stencil values, each `None` when that part is not cleared.
#[derive(Clone, Copy)]
struct ClearOp {
    colour: Option<[f32; 4]>,
    depth: Option<f32>,
    stencil: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct Active {
    colour: Cols,
    depth: Option<u32>,
    area: (u32, u32),
}

/// Between `BeginTiling` and `EndTiling`: one 1280x720 pair stands for the tile buffer.
#[derive(Clone, Copy, Debug)]
struct Tiling {
    /// Union of the tile rectangles (left, top, right, bottom).
    rect: (u32, u32, u32, u32),
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct PipeKey {
    vs: u32,
    ps: u32,
    attrs: Vec<(u32, u32, i32, u32)>,
    bindings: Vec<(u32, u32)>,
    topology: i32,
    blend: u32,
    /// Format and write mask (`RB_COLOR_MASK` nibble) of each colour attachment.
    /// (format, write mask) of the first `ncolours` attachments.
    colours: [(i32, u32); 4],
    ncolours: usize,
    depth: Option<(bool, bool, u32)>,
    /// Stencil functions and ops of both faces (`Shadows::stencil`); references and masks are dynamic.
    stencil: Option<[(u32, u32, u32, u32); 2]>,
    cull: (bool, bool, bool),
    /// Polygon offset on (`Shadows::depth_bias`); the values are dynamic.
    depth_bias: bool,
    samples: u32,
}

/// Xenos stencil op code to Vulkan.
fn stencil_op(v: u32) -> vk::StencilOp {
    match v & 7 {
        0 => vk::StencilOp::KEEP,
        1 => vk::StencilOp::ZERO,
        2 => vk::StencilOp::REPLACE,
        3 => vk::StencilOp::INCREMENT_AND_CLAMP,
        4 => vk::StencilOp::DECREMENT_AND_CLAMP,
        5 => vk::StencilOp::INVERT,
        6 => vk::StencilOp::INCREMENT_AND_WRAP,
        _ => vk::StencilOp::DECREMENT_AND_WRAP,
    }
}

/// Whether the variable is set, looked up once (for code run at every draw).
macro_rules! env_flag {
    ($name:literal) => {{
        static SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SET.get_or_init(|| std::env::var_os($name).is_some())
    }};
}

/// Largest index count a draw is believed to have.
const MAX_INDICES: u32 = 0x10_0000;

/// The declaration element that feeds attribute `va`, the `i`th of its shader.
fn element_of<'a>(va: &VertexAttr, i: usize, elements: &'a [VertexElement]) -> Option<&'a VertexElement> {
    // A usage the declaration lacks is patched by D3D (`0x9803F8B0`, unmatched path) into an unsigned
    // normalised 8_8_8_8 fetch at offset 0 of stream 0, with stream 0's stride: the first four bytes of
    // each vertex (the floor quad's "normal" is the low bytes of its X coordinate).
    static UNMATCHED: VertexElement = VertexElement { stream: 0, offset: 0, ty: 6, method: 0, usage: 0, usage_index: 0 };
    let found = va.usage.and_then(|u| elements.iter().find(|e| u32::from(e.usage) == u && e.usage_index == 0));
    match (found, va.usage) {
        (Some(e), _) => Some(e),
        (None, Some(_)) => Some(&UNMATCHED),
        // No usage (a fetch constant the guest wrote itself): the instruction's own stream (fetch constant
        // 95 - stream) and dword offset pick the element; the declaration order is the last resort.
        (None, None) => elements
            .iter()
            .find(|e| u32::from(e.stream) == 95u32.wrapping_sub(va.fetch_constant) && u32::from(e.offset) == 4 * va.offset)
            .or_else(|| elements.get(i))
            .or_else(|| elements.first()),
    }
}

/// Triangle-list indices of `count` groups of four vertices, `pattern` giving the corners of each group.
fn list_indices(count: u32, pattern: [u32; 6]) -> impl Iterator<Item = u32> {
    (0..count).flat_map(move |q| pattern.map(|v| q * 4 + v))
}

pub struct Renderer {
    pub(crate) recording: bool,
    /// Submission slots (command buffer, fence, upload ring, descriptor pool): the one being recorded is `cur`, its
    /// handles are copied into the fields below and `Gpu::cmd`/`Gpu::fence`.
    slots: Vec<Slot>,
    cur: usize,
    /// Draws recorded since the last submission.
    chunk_draws: u32,
    ring: vk::Buffer,
    _ring_mem: vk::DeviceMemory,
    ring_ptr: *mut u8,
    ring_off: usize,
    /// Copies of vertex streams in the ring for the indexed fetches the geometry cache cannot hold.
    mirrors: Mirrors,
    pub(crate) geom: GeomCache,
    set_layout: vk::DescriptorSetLayout,
    pipe_layout: vk::PipelineLayout,
    pool: vk::DescriptorPool,
    pipelines: FxMap<PipeKey, vk::Pipeline>,
    /// `VK_EXT_vertex_input_dynamic_state`: vertex layouts are set per draw and left out of the pipeline key.
    vid: Option<ash::ext::vertex_input_dynamic_state::Device>,
    /// `VK_EXT_depth_bias_control`, to give the constant depth bias in depth units.
    float_bias: Option<ash::ext::depth_bias_control::Device>,
    /// Keyed by (mag, min, three address modes, mip filter, top LOD, bottom LOD).
    samplers: FxMap<(u32, u32, u32, u32, u32, u32, u32, u32), vk::Sampler>,
    default_sampler: vk::Sampler,
    pub(crate) tex: TexCache,
    /// Texture base address to the texture object last resolved into it: a game may resolve into one header and
    /// present another (a front buffer) that aliases the same memory.
    pub(crate) resolved_base: FxMap<u32, u32>,
    /// Texture objects of a 16-bit fixed-point format (24-26) that received a Resolve from a floating-point target: held as
    /// floats while they stay resolved (see `res::float_texture_format`).
    pub(crate) float_dest: std::collections::HashSet<u32>,
    /// Depth resolve targets (R32_SFLOAT, filled by `resolve_depth`) to the key of their R8 stencil image and whether it is
    /// current (cleared when a colour resolve overwrites the target). Dropped with the target on eviction.
    pub(crate) depth_resolved: HashMap<u32, (u32, bool)>,
    next_stencil_key: u32,
    /// Mip layouts by (width, height, format, `mip_max`) of the textures whose chain is known.
    mip_chains: HashMap<(u32, u32, u32, u32), Option<std::sync::Arc<Vec<tiling::MipLevel>>>>,
    /// Whether the CPU reads each Resolve destination, by (base, width, height, format).
    cpu_readers: HashMap<(u32, u32, u32, u32), CpuReader>,
    /// (width, height, samples) -> colour surface drawn into last, and the frame each surface was last drawn into. The console's
    /// resolve reads EDRAM, so a surface object never drawn to resolves what another one of its size drew
    /// (their EDRAM bases are not readable from the object here, all read 0).
    pub(crate) edram_writer: HashMap<(u32, u32, u32), u32>,
    /// The same by EDRAM base and pitch, tried first: the size alone cannot tell surfaces apart.
    pub(crate) edram: Edram,
    pub(crate) drawn: HashMap<u32, u64>,
    active: Option<Active>,
    tiling: Option<Tiling>,
    /// `WN_GPU_PROF=1`: GPU timestamps around every render pass and draw.
    pub(crate) prof: Option<Prof>,
}

/// GPU timestamps of the frame being recorded (`WN_GPU_PROF`).
pub(crate) struct Prof {
    pool: vk::QueryPool,
    period: f64,
    n: u32,
    /// (query index at the pass start, query index at its end, description)
    spans: Vec<(u32, u32, String)>,
    open: Option<(u32, String)>,
    draws: u32,
    last: u32,
    /// Per draw: (query before, query after, description).
    dspans: Vec<(u32, u32, String)>,
    /// `WN_GPU_PROF=2`: also stamp every draw (each stamp drains the pipeline, which inflates small draws).
    per_draw: bool,
    /// Totals of the chunks of the frame already read back: (GPU ms, ms in passes, passes), per-pass and per-draw ms.
    acc: (f64, f64, usize),
    acc_spans: HashMap<String, (u32, f64)>,
    acc_draws: HashMap<String, (u32, f64)>,
}

const PROF_MAX: u32 = 4096;

/// How many submissions may be in flight: the GPU runs one while the CPU records the next.
const SLOTS: usize = 3;

pub(crate) fn slot_count() -> u32 {
    SLOTS as u32
}
/// A frame is submitted in chunks of at most this many draws or ring bytes, so the GPU starts early.
const CHUNK_DRAWS: u32 = 128;
const CHUNK_BYTES: usize = 8 << 20;

#[derive(Clone, Copy)]
struct Slot {
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    ring: vk::Buffer,
    ring_ptr: *mut u8,
    pool: vk::DescriptorPool,
    /// Submitted with `fence` and not yet waited for.
    pending: bool,
}

impl Renderer {
    /// The current slot's command buffer was submitted with its fence.
    pub(crate) fn mark_submitted(&mut self) {
        self.slots[self.cur].pending = true;
    }

    pub fn new(instance: &ash::Instance, phys: vk::PhysicalDevice, device: &ash::Device, cmds: &[(vk::CommandBuffer, vk::Fence)], dyn_vi: bool, float_bias: bool) -> Result<Renderer, String> {
        // SAFETY: valid device; every object is kept for the life of the process.
        unsafe {
            let new_buffer = |size: usize| -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8), String> {
            let ring = device
                .create_buffer(
                    &vk::BufferCreateInfo::default().size(size as u64).usage(
                        vk::BufferUsageFlags::VERTEX_BUFFER
                            | vk::BufferUsageFlags::INDEX_BUFFER
                            | vk::BufferUsageFlags::UNIFORM_BUFFER
                            | vk::BufferUsageFlags::STORAGE_BUFFER
                            | vk::BufferUsageFlags::TRANSFER_SRC
                            | vk::BufferUsageFlags::TRANSFER_DST,
                    ),
                    None,
                )
                .map_err(vkerr)?;
            let req = device.get_buffer_memory_requirements(ring);
            let mt = crate::vk::find_memory(instance, phys, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
                .ok_or("no host-visible memory")?;
            let mem = device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None).map_err(vkerr)?;
            device.bind_buffer_memory(ring, mem, 0).map_err(vkerr)?;
            let ring_ptr = device.map_memory(mem, 0, size as u64, vk::MemoryMapFlags::empty()).map_err(vkerr)?.cast::<u8>();
            Ok((ring, mem, ring_ptr))
            };
            let (ring, mem, ring_ptr) = new_buffer(RING_SIZE)?;

            let mut b = vec![
                vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC).descriptor_count(1).stage_flags(vk::ShaderStageFlags::VERTEX),
                vk::DescriptorSetLayoutBinding::default().binding(1).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
                // boolean and loop constants of both stages (`xenos::glsl::BOOL_LOOP_BINDING`)
                vk::DescriptorSetLayoutBinding::default().binding(2).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC).descriptor_count(1).stage_flags(vk::ShaderStageFlags::ALL_GRAPHICS),
                // the upload ring as `uint[]`, read by the vertex fetches indexed with a computed register
                vk::DescriptorSetLayoutBinding::default().binding(xenos::glsl::VERTEX_DATA_BINDING).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::VERTEX),
            ];
            for i in 0..16 {
                b.push(vk::DescriptorSetLayoutBinding::default().binding(16 + i).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(1).stage_flags(vk::ShaderStageFlags::ALL_GRAPHICS));
                b.push(vk::DescriptorSetLayoutBinding::default().binding(32 + i).descriptor_type(vk::DescriptorType::SAMPLER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::ALL_GRAPHICS));
            }
            let set_layout = device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&b), None).map_err(vkerr)?;
            let layouts = [set_layout];
            let pipe_layout = device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts), None).map_err(vkerr)?;
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC, descriptor_count: 3 * MAX_SETS },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: MAX_SETS },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 16 * MAX_SETS },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: 16 * MAX_SETS },
            ];
            let new_pool = || device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(MAX_SETS).pool_sizes(&sizes), None).map_err(vkerr);
            let pool = new_pool()?;
            let mut slots = vec![Slot { cmd: cmds[0].0, fence: cmds[0].1, ring, ring_ptr, pool, pending: false }];
            for &(cmd, fence) in &cmds[1..] {
                let (ring, _, ring_ptr) = new_buffer(RING_SIZE)?;
                slots.push(Slot { cmd, fence, ring, ring_ptr, pool: new_pool()?, pending: false });
            }
            let default_sampler = device
                .create_sampler(&vk::SamplerCreateInfo::default().mag_filter(vk::Filter::NEAREST).min_filter(vk::Filter::NEAREST), None)
                .map_err(vkerr)?;
            Ok(Renderer {
                recording: false,
                slots,
                cur: 0,
                chunk_draws: 0,
                ring,
                _ring_mem: mem,
                ring_ptr,
                ring_off: 0,
                geom: {
                    let (buffer, memory, ptr) = new_buffer(geom::SIZE)?;
                    GeomCache::new(buffer, memory, ptr)
                },
                mirrors: Default::default(),
                set_layout,
                pipe_layout,
                pool,
                pipelines: Default::default(),
                vid: dyn_vi.then(|| ash::ext::vertex_input_dynamic_state::Device::new(instance, device)),
                float_bias: float_bias.then(|| ash::ext::depth_bias_control::Device::new(instance, device)),
                samplers: Default::default(),
                default_sampler,
                tex: TexCache::new(),
                resolved_base: Default::default(),
                float_dest: Default::default(),
                depth_resolved: HashMap::new(),
                next_stencil_key: STENCIL_ALIAS_BASE,
                mip_chains: HashMap::new(),
                cpu_readers: HashMap::new(),
                edram_writer: HashMap::new(),
                edram: Edram::default(),
                drawn: Default::default(),
                active: None,
                tiling: None,
                prof: if std::env::var_os("WN_GPU_PROF").is_some() {
                    let pool = device
                        .create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(PROF_MAX), None)
                        .map_err(vkerr)?;
                    let period = f64::from(instance.get_physical_device_properties(phys).limits.timestamp_period);
                    Some(Prof { per_draw: std::env::var("WN_GPU_PROF").is_ok_and(|v| v == "2"), pool, period, n: 0, spans: Vec::new(), open: None, draws: 0, last: 0, dspans: Vec::new(), acc: (0.0, 0.0, 0), acc_spans: HashMap::new(), acc_draws: HashMap::new() })
                } else {
                    None
                },
            })
        }
    }
}

fn guest_bytes(addr: u32, len: usize) -> &'static [u8] {
    // SAFETY: guest memory is a fixed mapping; callers read ranges the guest's own objects describe.
    unsafe { std::slice::from_raw_parts(mem::ptr(addr), len) }
}

fn hash_bytes(b: &[u8]) -> u64 {
    const P: u64 = 0x100_0000_01b3;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let (words, rest) = b.as_chunks::<8>();
    // Four independent lanes: one multiply chain is latency-bound (textures are hashed at every draw).
    let (quads, tail) = words.as_chunks::<4>();
    let mut l = [h, h ^ 1, h ^ 2, h ^ 3];
    for q in quads {
        for (lane, c) in l.iter_mut().zip(q) {
            *lane = (*lane ^ u64::from_le_bytes(*c)).wrapping_mul(P).rotate_left(5);
        }
    }
    for x in l {
        h = (h ^ x).wrapping_mul(P).rotate_left(5);
    }
    for c in tail {
        h = (h ^ u64::from_le_bytes(*c)).wrapping_mul(P).rotate_left(5);
    }
    for &x in rest {
        h = (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn blend_factor(code: u32) -> vk::BlendFactor {
    use vk::BlendFactor as B;
    match code {
        0 => B::ZERO,
        1 => B::ONE,
        4 => B::SRC_COLOR,
        5 => B::ONE_MINUS_SRC_COLOR,
        6 => B::SRC_ALPHA,
        7 => B::ONE_MINUS_SRC_ALPHA,
        8 => B::DST_COLOR,
        9 => B::ONE_MINUS_DST_COLOR,
        10 => B::DST_ALPHA,
        11 => B::ONE_MINUS_DST_ALPHA,
        12 => B::CONSTANT_COLOR,
        13 => B::ONE_MINUS_CONSTANT_COLOR,
        14 => B::CONSTANT_ALPHA,
        15 => B::ONE_MINUS_CONSTANT_ALPHA,
        16 => B::SRC_ALPHA_SATURATE,
        _ => B::ONE,
    }
}

fn blend_op(code: u32) -> vk::BlendOp {
    match code {
        1 => vk::BlendOp::SUBTRACT,
        2 => vk::BlendOp::MIN,
        3 => vk::BlendOp::MAX,
        4 => vk::BlendOp::REVERSE_SUBTRACT,
        _ => vk::BlendOp::ADD,
    }
}

fn address_mode(a: Address) -> vk::SamplerAddressMode {
    match a {
        Address::Repeat => vk::SamplerAddressMode::REPEAT,
        Address::MirroredRepeat | Address::MirrorClampToEdge | Address::MirrorClampToHalfway | Address::MirrorClampToBorder => vk::SamplerAddressMode::MIRRORED_REPEAT,
        Address::ClampToEdge | Address::ClampToHalfway => vk::SamplerAddressMode::CLAMP_TO_EDGE,
        Address::ClampToBorder => vk::SamplerAddressMode::CLAMP_TO_BORDER,
    }
}

fn swizzle(code: u8, own: vk::ComponentSwizzle) -> vk::ComponentSwizzle {
    match code {
        0 => vk::ComponentSwizzle::R,
        1 => vk::ComponentSwizzle::G,
        2 => vk::ComponentSwizzle::B,
        3 => vk::ComponentSwizzle::A,
        4 => vk::ComponentSwizzle::ZERO,
        5 => vk::ComponentSwizzle::ONE,
        _ => own,
    }
}

/// How a draw gets its vertices.
#[derive(Clone, Copy, Debug)]
pub enum Source {
    /// `DrawVertices(start, count)` from the bound streams.
    Streams { start: u32, count: u32 },
    /// `DrawIndexedVertices(start_index, base_vertex, index_count)`.
    Indexed { start_index: u32, base_vertex: i32, count: u32 },
    /// `DrawVerticesUP(count, data, stride)`.
    UserData { count: u32, data: u32, stride: u32 },
}

/// A rectangle of a guest `D3DRECT` (left, top, right, bottom).
pub type Rect = (i32, i32, i32, i32);

impl Gpu {
    /// Begins the frame's command buffer if it is not recording.
    pub(crate) fn ensure_recording(&mut self) -> Result<(), String> {
        if self.r.recording {
            return Ok(());
        }
        // SAFETY: the previous submission completed (present waits for its fence).
        unsafe {
            self.device.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty()).map_err(vkerr)?;
            self.device.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(vkerr)?;
            self.device.reset_descriptor_pool(self.r.pool, vk::DescriptorPoolResetFlags::empty()).map_err(vkerr)?;
        }
        self.r.ring_off = 0;
        self.r.mirrors.clear();
        self.r.chunk_draws = 0;
        self.r.recording = true;
        if let Some(p) = self.r.prof.as_mut() {
            // SAFETY: recording; the pool is only used by this command buffer.
            unsafe { self.device.cmd_reset_query_pool(self.cmd, p.pool, 0, PROF_MAX) };
            p.n = 0;
            p.spans.clear();
            p.dspans.clear();
            p.open = None;
            self.prof_stamp();
        }
        Ok(())
    }

    /// Writes a GPU timestamp (`WN_GPU_PROF`); returns its query index.
    pub(crate) fn prof_stamp(&mut self) -> u32 {
        let Some(p) = self.r.prof.as_mut() else { return 0 };
        let i = p.n.min(PROF_MAX - 1);
        p.n += 1;
        p.last = i;
        // SAFETY: recording; index below the pool size.
        unsafe { self.device.cmd_write_timestamp(self.cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, p.pool, i) };
        i
    }

    /// Reads the timestamps of the submitted chunk back (its fence has signalled) into the frame's totals.
    pub(crate) fn prof_collect(&mut self) {
        let Some(p) = self.r.prof.as_mut() else { return };
        let n = p.n.min(PROF_MAX) as usize;
        if n < 2 {
            return;
        }
        let mut t = vec![0u64; n];
        // SAFETY: the pool holds n written queries and the chunk's fence has signalled.
        let ok = unsafe { self.device.get_query_pool_results(p.pool, 0, &mut t, vk::QueryResultFlags::TYPE_64) }.is_ok();
        if !ok {
            return;
        }
        let ms = |a: u32, b: u32| (t[b as usize].wrapping_sub(t[a as usize])) as f64 * p.period / 1e6;
        let sum: f64 = p.spans.iter().map(|(a, b, _)| ms(*a, *b)).sum();
        p.acc.0 += ms(0, n as u32 - 1);
        p.acc.1 += sum;
        p.acc.2 += p.spans.len();
        for (a, b, d) in &p.spans {
            let e = p.acc_spans.entry(d.clone()).or_default();
            e.0 += 1;
            e.1 += ms(*a, *b);
        }
        for (a, b, d) in &p.dspans {
            let e = p.acc_draws.entry(d.clone()).or_default();
            e.0 += 1;
            e.1 += ms(*a, *b);
        }
        p.n = 0;
        p.spans.clear();
        p.dspans.clear();
    }

    /// Prints the frame's totals (all its chunks) and the slowest passes and draws.
    pub(crate) fn prof_report(&mut self, frame: u64) {
        self.prof_collect();
        let Some(p) = self.r.prof.as_mut() else { return };
        let (total, sum, passes) = std::mem::take(&mut p.acc);
        let spans = std::mem::take(&mut p.acc_spans);
        let draws = std::mem::take(&mut p.acc_draws);
        if frame % 60 != 0 || passes == 0 {
            return;
        }
        let top = |m: HashMap<String, (u32, f64)>| {
            let mut v: Vec<_> = m.into_iter().collect();
            v.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
            v
        };
        eprintln!("[prof] frame {frame}: GPU {total:.1} ms, in passes {sum:.1} ms ({passes} passes), outside {:.1} ms", total - sum);
        for (d, (c, m)) in top(spans).iter().take(8) {
            eprintln!("[prof]   {c}x {d}: {m:.2} ms");
        }
        for (d, (c, m)) in top(draws).iter().take(10) {
            eprintln!("[prof]   draw {c}x {d}: {m:.2} ms");
        }
    }

    /// Submits what is recorded (without waiting for it) when the chunk is large, then records on the next slot,
    /// waiting only if the GPU still holds that slot. A frame can need more upload space than one ring holds (FC3
    /// issues over a thousand draws, each with two constant blocks and its vertices), and submitting early lets the
    /// GPU run while the CPU keeps translating the guest's draws.
    fn flush_ring_if_high(&mut self) -> Result<(), String> {
        if self.r.ring_off <= CHUNK_BYTES && self.r.chunk_draws < CHUNK_DRAWS {
            return Ok(());
        }
        self.submit_chunk()
    }

    /// Submits what is recorded and records on the next slot (see [`Gpu::flush_ring_if_high`]).
    fn submit_chunk(&mut self) -> Result<(), String> {
        self.end_rendering();
        let cmds = [self.cmd];
        // SAFETY: recording with no open rendering instance; the slot we move to is waited for before reuse.
        unsafe {
            self.device.end_command_buffer(self.cmd).map_err(vkerr)?;
            self.r.recording = false;
            self.device.queue_submit(self.queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], self.fence).map_err(vkerr)?;
            let cur = self.r.cur;
            self.r.slots[cur].pending = true;
            if self.r.prof.is_some() {
                // Profiling serialises the chunks so each one's timestamps can be read before the pool is reused.
                self.device.wait_for_fences(&[self.fence], true, u64::MAX).map_err(vkerr)?;
                self.prof_collect();
            }
            let next = (cur + 1) % self.r.slots.len();
            self.r.cur = next;
            let s = self.r.slots[next];
            if s.pending {
                let t0 = std::time::Instant::now();
                self.device.wait_for_fences(&[s.fence], true, u64::MAX).map_err(vkerr)?;
                FLUSH_STATS.lock().unwrap().0 += 1;
                FLUSH_STATS.lock().unwrap().1 += t0.elapsed().as_secs_f64();
                self.device.reset_fences(&[s.fence]).map_err(vkerr)?;
                self.r.slots[next].pending = false;
            }
            self.cmd = s.cmd;
            self.fence = s.fence;
            self.r.ring = s.ring;
            self.r.ring_ptr = s.ring_ptr;
            self.r.pool = s.pool;
        }
        self.ensure_recording()
    }

    /// Waits for every submission in flight (the frame's last one included) and frees their fences.
    pub(crate) fn wait_all_submitted(&mut self) -> Result<(), String> {
        let pending: Vec<vk::Fence> = self.r.slots.iter().filter(|s| s.pending).map(|s| s.fence).collect();
        if !pending.is_empty() {
            // SAFETY: the fences were submitted and not yet reset.
            unsafe {
                self.device.wait_for_fences(&pending, true, u64::MAX).map_err(vkerr)?;
                self.device.reset_fences(&pending).map_err(vkerr)?;
            }
            self.r.slots.iter_mut().for_each(|s| s.pending = false);
        }
        Ok(())
    }

    /// Room for a draw's geometry: in the cache when the draw is admitted to it (the caller has checked that it
    /// fits), else in the ring.
    fn data_alloc(&mut self, cached: bool, size: usize, align: usize) -> Result<usize, String> {
        if cached {
            self.r.geom.alloc(size, align).ok_or_else(|| "geometry cache full".into())
        } else {
            self.ring_alloc(size, align)
        }
    }

    fn data_slice(&mut self, cached: bool, off: usize, len: usize) -> &mut [u8] {
        if cached { self.r.geom.slice(off, len) } else { self.ring_slice(off, len) }
    }

    /// The index buffer object bound to the device. The device's own slot, not the `SetIndices` hook's copy: the
    /// guest also binds index buffers by storing the slot directly, which the hook never sees.
    fn index_buffer(st: &State, dev: u32) -> u32 {
        match layout::current().index_buffer.map_or(0, |o| mem::r32(dev + o)) {
            0 => st.indices,
            o => o,
        }
    }

    /// What identifies a draw's geometry in the cache, `None` when it cannot be cached.
    fn geom_key(&self, st: &State, dev: u32, prim: u32, src: Source, attrs: &[VertexAttr], elements: &[VertexElement]) -> Option<geom::Key> {
        let (ib, count, start) = match src {
            Source::Streams { start, count } => (0, count, start),
            Source::Indexed { start_index, base_vertex, count } => {
                let obj = Self::index_buffer(st, dev);
                if obj == 0 || count > MAX_INDICES {
                    return None;
                }
                let a = decode::read_vertex_buffer(obj).address + 2 * start_index;
                if a < mem::PHYS_VIEWS[0] || !mem::in_physical_views(a, 2 * count as usize) {
                    return None;
                }
                (a, count, base_vertex as u32)
            }
            Source::UserData { .. } => return None,
        };
        if count == 0 {
            return None;
        }
        // A stream read by computed fetches alone is not part of the draw's own data (`cached_indexed_streams`), and
        // the indices of a draw that has any keep their numbering.
        let raw_indices = attrs.iter().any(|a| a.indexed.is_some());
        let mut key = geom::Key { ib, count, start, prim, raw_indices, nstreams: 0, streams: [(0, 0, 0); geom::STREAMS] };
        for (i, va) in attrs.iter().enumerate().filter(|(_, va)| va.indexed.is_none()) {
            let stream = u32::from(element_of(va, i, elements)?.stream);
            if key.streams().iter().any(|s| s.0 == stream) {
                continue;
            }
            let (base, stride, _) = self.stream_source(st, dev, src, stream, va.stride).ok()?;
            if stride == 0 || base < mem::PHYS_VIEWS[0] || key.nstreams as usize == geom::STREAMS {
                return None;
            }
            key.streams[key.nstreams as usize] = (stream, base, stride);
            key.nstreams += 1;
        }
        Some(key)
    }

    /// (guest address, stride, bytes) of a stream that the shader indexes with a computed register: it is uploaded
    /// whole, up to what the fetches can read.
    fn indexed_stream(&self, st: &State, dev: u32, src: Source, stream: u32, instr_stride: Option<u32>) -> Result<(u32, u32, usize), String> {
        let (base, stride, avail) = self.stream_source(st, dev, src, stream, instr_stride)?;
        if stride == 0 {
            return Err(format!("stream {stream} stride 0"));
        }
        let mut len = if avail == 0 { INDEXED_STREAM_CAP } else { avail as usize };
        if len > INDEXED_STREAM_CAP {
            crate::native::warn_once(&format!("indexed vertex stream {stream} is {len} bytes: only the first {INDEXED_STREAM_CAP} are readable"));
            len = INDEXED_STREAM_CAP;
        }
        Ok((base, stride, len - len % stride as usize))
    }

    /// The streams of a draw's indexed fetches as (guest address, length) and offset into the geometry cache, `None`
    /// unless all of them are there. Each is admitted like a draw, on its own: the draws that share an instance
    /// stream share its copy, which otherwise is hashed at every draw and uploaded at every chunk.
    fn cached_indexed_streams(&mut self, st: &State, dev: u32, src: Source, attrs: &[VertexAttr], elements: &[VertexElement]) -> Option<Vec<((u32, usize), usize)>> {
        if matches!(src, Source::UserData { .. }) {
            return None;
        }
        let mut streams = Vec::new();
        for (i, va) in attrs.iter().enumerate().filter(|(_, va)| va.indexed.is_some()) {
            let stream = u32::from(element_of(va, i, elements)?.stream);
            let (base, _, len) = self.indexed_stream(st, dev, src, stream, va.stride).ok()?;
            if base < mem::PHYS_VIEWS[0] || !mem::in_physical_views(base, len) {
                return None;
            }
            if !streams.contains(&(base, len)) {
                streams.push((base, len));
            }
        }
        let mut out = Vec::with_capacity(streams.len());
        let count = streams.len();
        for (base, len) in streams {
            // A key no draw has: no primitive type is `u32::MAX`.
            let mut key = geom::Key { ib: 0, count: len as u32, start: 0, prim: u32::MAX, raw_indices: false, nstreams: 1, streams: [(0, 0, 0); geom::STREAMS] };
            key.streams[0] = (0, base, 1);
            let admit = match self.r.geom.lookup(&key) {
                geom::Lookup::Hit(c) => {
                    out.push(((base, len), c.streams[0] as usize));
                    continue;
                }
                geom::Lookup::Miss { admit } => admit,
            };
            let epoch = watch::epoch();
            let (mut list, mut seen) = (Vec::new(), Vec::new());
            if geom::vertex_granules(&key, 0, len as u32, None, &mut list).is_none() || !watch::track(&list, &mut seen) {
                continue;
            }
            let data = admit.then(|| self.r.geom.alloc(len, 16)).flatten().map(|off| {
                swap_copy(self.r.geom.slice(off, len), guest_bytes(base, len), 2);
                out.push(((base, len), off));
                let mut offsets = [0; geom::STREAMS];
                offsets[0] = off as u32;
                geom::Cached { vcount: 0, first_vertex: 0, vertex_offset: 0, indices: None, streams: offsets }
            });
            self.r.geom.insert(key, seen, epoch, data);
        }
        (out.len() == count).then_some(out)
    }

    fn ring_alloc(&mut self, size: usize, align: usize) -> Result<usize, String> {
        let off = self.r.ring_off.div_ceil(align) * align;
        if off + size > RING_SIZE {
            return Err("upload ring full".into());
        }
        self.r.ring_off = off + size;
        Ok(off)
    }

    fn ring_slice(&mut self, off: usize, len: usize) -> &mut [u8] {
        // SAFETY: the range was handed out by ring_alloc inside the mapped ring.
        unsafe { std::slice::from_raw_parts_mut(self.r.ring_ptr.add(off), len) }
    }

    /// Ends the open rendering instance (a full memory barrier follows, so later passes see its writes).
    pub(crate) fn end_rendering(&mut self) {
        if self.r.active.take().is_some() {
            count(0);
            // SAFETY: recording with an open rendering instance.
            unsafe {
                self.device.cmd_end_rendering(self.cmd);
                if self.r.prof.is_some() {
                    let e = self.prof_stamp();
                    let p = self.r.prof.as_mut().unwrap();
                    if let Some((a, l)) = p.open.take() {
                        let d = p.draws;
                        p.spans.push((a, e, format!("{l} draws~{}", d.next_power_of_two().min(1024))));
                    }
                }
                let b = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
                // Attachment writes only (store ops land in these stages); the dependency chain from earlier
                // transfers goes through the layout barriers, whose destination is ALL_COMMANDS.
                let writes = vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS;
                let uses = writes | vk::PipelineStageFlags::VERTEX_SHADER | vk::PipelineStageFlags::FRAGMENT_SHADER | vk::PipelineStageFlags::TRANSFER;
                self.device.cmd_pipeline_barrier(self.cmd, writes, uses, vk::DependencyFlags::empty(), &[b], &[], &[]);
            }
        }
    }

    /// Moves image `key` to `to` (a full barrier); not allowed inside a rendering instance.
    pub(crate) fn transition(&mut self, key: u32, to: vk::ImageLayout) {
        let Some(img) = self.images.get_mut(&key) else { return };
        if img.layout == to {
            return;
        }
        count(1);
        let aspect = if matches!(img.kind, Kind::Depth { .. }) { vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL } else { vk::ImageAspectFlags::COLOR };
        let b = vk::ImageMemoryBarrier::default()
            .old_layout(img.layout)
            .new_layout(to)
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(img.image)
            .subresource_range(vk::ImageSubresourceRange { aspect_mask: aspect, base_mip_level: 0, level_count: vk::REMAINING_MIP_LEVELS, base_array_layer: 0, layer_count: if matches!(img.kind, Kind::Texture { cube: true, .. }) { 6 } else { 1 } });
        // SAFETY: recording, outside a rendering instance.
        unsafe { self.device.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[], &[], &[b]) };
        img.layout = to;
    }

    /// The colour/depth keys the next draw or clear renders into.
    fn target_keys(&mut self, st: &State) -> Result<(Cols, Option<u32>), String> {
        if self.r.tiling.is_some() {
            // The tile set stands for the whole frame in EDRAM: same sample count and formats as the surfaces being tiled.
            let samples = if st.render_targets[0] != 0 { decode::read_surface_header(st.render_targets[0]).samples() } else { 1 };
            let mut cols = Cols { k: [0; 4], n: 0 };
            for (i, &o) in st.render_targets.iter().enumerate() {
                if o == 0 && i > 0 {
                    break;
                }
                let fmt = if o == 0 { vk::Format::R8G8B8A8_UNORM } else { crate::res::colour_format(decode::read_surface_header(o).colour_format()) };
                let key = if i == 0 { TILE_COLOUR } else { TILE_COLOUR_N + i as u32 };
                self.ensure_image(key, 1280, 720, fmt, Kind::Colour { samples })?;
                cols.k[i] = key;
                cols.n += 1;
            }
            let df = self.depth_format();
            self.ensure_image(TILE_DEPTH, 1280, 720, df, Kind::Depth { samples })?;
            return Ok((cols, Some(TILE_DEPTH)));
        }
        let rt = st.render_targets[0];
        if rt == 0 {
            // Depth-only pass (shadow maps, depth pre-pass): no colour attachment at all.
            if st.depth == 0 {
                return Err("no render target".into());
            }
            self.surface_image(st.depth, true)?;
            return Ok((Cols { k: [0; 4], n: 0 }, Some(st.depth)));
        }
        self.surface_image(rt, false)?;
        let mut cols = Cols::one(rt);
        for &o in &st.render_targets[1..] {
            if o == 0 {
                break;
            }
            // Attachments of one rendering instance share a sample count and (here) a size.
            self.surface_image(o, false)?;
            let (a, b) = (&self.images[&rt], &self.images[&o]);
            if (a.samples, a.width, a.height) != (b.samples, b.width, b.height) {
                crate::native::warn_once(&format!("render target {o:#x} ({}x{} x{}) differs from {rt:#x} ({}x{} x{}) in size or samples: dropped", b.width, b.height, b.samples, a.width, a.height, a.samples));
                break;
            }
            cols.k[cols.n] = o;
            cols.n += 1;
        }
        let depth = if st.depth != 0 {
            self.surface_image(st.depth, true)?;
            // Attachments of one rendering instance share a sample count.
            if self.images[&st.depth].samples == self.images[&rt].samples {
                Some(st.depth)
            } else {
                crate::native::warn_once(&format!("depth {:#x} (x{}) and colour {rt:#x} (x{}) differ in sample count: depth test off", st.depth, self.images[&st.depth].samples, self.images[&rt].samples));
                None
            }
        } else {
            None
        };
        Ok((cols, depth))
    }

    /// Opens a rendering instance on (`colour`, `depth`) unless already open there.
    fn begin_target(&mut self, colour: Cols, depth: Option<u32>) -> Result<(), String> {
        self.begin_target_clearing(colour, depth, None).map(|_| ())
    }

    /// As `begin_target`; `clear` is applied as load ops when a new instance is opened (returns `true`): the
    /// attachment contents are then never read from memory. Otherwise the caller clears inside the open instance.
    fn begin_target_clearing(&mut self, colour: Cols, depth: Option<u32>, clear: Option<ClearOp>) -> Result<bool, String> {
        if let Some(a) = self.r.active {
            if a.colour == colour && a.depth == depth {
                return Ok(false);
            }
        }
        self.end_rendering();
        count(2);
        // Target 0 last: it wins when the headers of a set of targets name one EDRAM range.
        for &k in colour.keys().iter().rev() {
            if k < 0xFFFF_0000 {
                let i = &self.images[&k];
                self.r.edram_writer.insert((i.width, i.height, i.samples), k);
                self.r.drawn.insert(k, crate::native::frame());
                self.r.edram.wrote(k, View::of(&decode::read_surface_header(k)));
            }
        }
        let (cw, ch) = {
            let i = &self.images[if colour.n > 0 { &colour.k[0] } else { depth.as_ref().ok_or("rendering without attachments")? }];
            (i.width, i.height)
        };
        let mut ca = Vec::new();
        for &k in colour.keys() {
            self.transition(k, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
            ca.push(
                vk::RenderingAttachmentInfo::default()
                    .image_view(self.images[&k].view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(if clear.is_some_and(|c| c.colour.is_some()) { vk::AttachmentLoadOp::CLEAR } else { vk::AttachmentLoadOp::LOAD })
                    .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: clear.and_then(|c| c.colour).unwrap_or([0.0; 4]) } })
                    .store_op(vk::AttachmentStoreOp::STORE),
            );
        }
        let (mut w, mut h) = (cw, ch);
        let dview = depth.map(|d| {
            self.transition(d, vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
            let i = &self.images[&d];
            (w, h) = (w.min(i.width), h.min(i.height));
            i.view
        });
        let ds_att = |v: vk::ImageView, z: Option<f32>, st: Option<u32>| {
            let (op, val) = match (z, st) {
                (None, None) => (vk::AttachmentLoadOp::LOAD, vk::ClearDepthStencilValue::default()),
                (z, st) => (vk::AttachmentLoadOp::CLEAR, vk::ClearDepthStencilValue { depth: z.unwrap_or(0.0), stencil: st.unwrap_or(0) }),
            };
            vk::RenderingAttachmentInfo::default()
                .image_view(v)
                .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                .load_op(op)
                .clear_value(vk::ClearValue { depth_stencil: val })
                .store_op(vk::AttachmentStoreOp::STORE)
        };
        let da = dview.map(|v| ds_att(v, clear.and_then(|c| c.depth), None));
        let sa = dview.map(|v| ds_att(v, None, clear.and_then(|c| c.stencil)));
        let mut info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: w, height: h } })
            .layer_count(1)
            .color_attachments(&ca);
        if let (Some(d), Some(st)) = (da.as_ref(), sa.as_ref()) {
            info = info.depth_attachment(d).stencil_attachment(st);
        }
        // SAFETY: recording, no open rendering instance, attachments in the layouts given.
        unsafe { self.device.cmd_begin_rendering(self.cmd, &info) };
        if self.r.prof.is_some() {
            let a = self.prof_stamp();
            let label = format!("{w}x{h} {:?} x{} depth {:?} samples {:?}", colour.keys().first().map(|k| self.images[k].format), colour.n, depth.map(|d| self.images[&d].format), colour.keys().first().map(|k| self.images[k].samples));
            let p = self.r.prof.as_mut().unwrap();
            p.open = Some((a, label));
            p.draws = 0;
        }
        self.r.active = Some(Active { colour, depth, area: (w, h) });
        Ok(true)
    }

    /// `Clear(flags, colour, z)`: D3DCLEAR_TARGET0..3 0x1, 0x2, 0x4, 0x8 (one bit per render target), ZBUFFER 0x10,
    /// STENCIL 0x20 (360 values).
    pub fn clear(&mut self, st: &State, rects: &[Rect], flags: u32, colour: [f32; 4], z: f32, stencil: u32) -> Result<(), String> {
        if crate::passes::active() {
            self.pass_flush();
            eprintln!("[pass] clear flags {flags:#x} colour {colour:?} z {z} stencil {stencil:#x} rects {} targets {:x?}", rects.len(), st.render_targets);
        }
        self.ensure_recording()?;
        let (c, d) = self.target_keys(st)?;
        // Load ops clear every bound target or none.
        let bound = (1u32 << c.n) - 1;
        let full = rects.is_empty() && (flags & bound == bound || flags & bound == 0);
        let op = full.then(|| ClearOp {
            colour: (flags & bound != 0).then_some(colour),
            depth: (flags & 0x10 != 0 && d.is_some()).then_some(z.clamp(0.0, 1.0)),
            stencil: (flags & 0x20 != 0 && d.is_some()).then_some(stencil & 0xFF),
        });
        if self.begin_target_clearing(c, d, op)? && op.is_some() {
            return Ok(());
        }
        self.clear_attachments(rects, flags & 0xF, flags & 0x30, colour, z, stencil);
        Ok(())
    }

    fn clear_attachments(&mut self, rects: &[Rect], targets: u32, ds: u32, colour: [f32; 4], z: f32, stencil: u32) {
        let Some(a) = self.r.active else { return };
        let mut att = Vec::new();
        for i in (0..a.colour.n as u32).filter(|i| targets & (1 << i) != 0) {
            att.push(vk::ClearAttachment {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                color_attachment: i,
                clear_value: vk::ClearValue { color: vk::ClearColorValue { float32: colour } },
            });
        }
        if ds != 0 && a.depth.is_some() {
            // D3DCLEAR_ZBUFFER 0x10, D3DCLEAR_STENCIL 0x20: each aspect only when asked.
            let mut aspect = vk::ImageAspectFlags::empty();
            if ds & 0x10 != 0 {
                aspect |= vk::ImageAspectFlags::DEPTH;
            }
            if ds & 0x20 != 0 {
                aspect |= vk::ImageAspectFlags::STENCIL;
            }
            att.push(vk::ClearAttachment {
                aspect_mask: aspect,
                color_attachment: 0,
                clear_value: vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: z.clamp(0.0, 1.0), stencil: stencil & 0xFF } },
            });
        }
        if att.is_empty() {
            return;
        }
        let full = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: a.area.0, height: a.area.1 } };
        let mut cr: Vec<vk::ClearRect> = rects
            .iter()
            .filter_map(|&(l, tp, r, b)| {
                let (l, tp) = (l.max(0), tp.max(0));
                let (r, b) = (r.min(a.area.0 as i32), b.min(a.area.1 as i32));
                (r > l && b > tp).then(|| vk::ClearRect {
                    rect: vk::Rect2D { offset: vk::Offset2D { x: l, y: tp }, extent: vk::Extent2D { width: (r - l) as u32, height: (b - tp) as u32 } },
                    base_array_layer: 0,
                    layer_count: 1,
                })
            })
            .collect();
        if cr.is_empty() {
            cr.push(vk::ClearRect { rect: full, base_array_layer: 0, layer_count: 1 });
        }
        // SAFETY: recording inside a rendering instance with the attachments cleared.
        unsafe { self.device.cmd_clear_attachments(self.cmd, &att, &cr) };
    }

    /// `BeginTiling`: from here, rendering goes to a 1280x720 pair (cleared), viewport = union of the tiles.
    pub fn begin_tiling(&mut self, st: &State, tiles: &[Rect], clear: bool, colour: u32, z: f32, stencil: u32) -> Result<(), String> {
        self.ensure_recording()?;
        self.end_rendering();
        let mut u = (u32::MAX, u32::MAX, 0u32, 0u32);
        for &(l, tp, r, b) in tiles {
            u = (u.0.min(l.max(0) as u32), u.1.min(tp.max(0) as u32), u.2.max(r.max(0) as u32), u.3.max(b.max(0) as u32));
        }
        if u.2 <= u.0 || u.3 <= u.1 {
            u = (0, 0, 1280, 720);
        }
        self.r.tiling = Some(Tiling { rect: u });
        let (c, d) = self.target_keys(st)?;
        let op = clear.then(|| ClearOp { colour: Some(d3dcolor(colour)), depth: Some(z.clamp(0.0, 1.0)), stencil: Some(stencil & 0xFF) });
        if !self.begin_target_clearing(c, d, op)? && clear {
            self.clear_attachments(&[], 0xF, 0x30, d3dcolor(colour), z, stencil);
        }
        Ok(())
    }

    /// `EndTiling`: resolve the tile pair into the destination texture and leave tiling.
    pub fn end_tiling(&mut self, dest: u32) -> Result<(), String> {
        self.ensure_recording()?;
        self.end_rendering();
        if self.r.tiling.take().is_none() || dest == 0 {
            // no tiling in progress, or nothing to resolve to (the frame is presented from the tiles)
            return Ok(());
        }
        self.changing_target(dest, |me| me.copy_to_texture(TILE_COLOUR, dest, None, (0, 0)))
    }

    /// Whether a `BeginTiling` is in progress.
    pub fn tiling(&self) -> bool {
        self.r.tiling.is_some()
    }

    /// The surface holding the EDRAM content `want` (the view of surface `obj`) addresses, when it is another one, and
    /// how many of its pixels stand for one of `obj`'s. `None` when unknown or not convertible by a blit.
    fn edram_source(&self, obj: u32, want: View) -> Option<(Writer, (u32, u32))> {
        let w = self.r.edram.writer(want).filter(|w| w.key != obj)?;
        let ((ax, ay), (bx, by)) = (want.scale(), w.view.scale());
        let scale = (ax / bx.max(1), ay / by.max(1));
        let (i, o) = (self.images.get(&w.key)?, self.images.get(&obj)?);
        // the same sample layout, or a single-sample writer read through a multisampled view
        let ok = (ax, ay) == (bx, by) || (w.view.samples == 1 && i.width >= o.width * scale.0 && i.height >= o.height * scale.1);
        ok.then_some((w, scale))
    }

    /// Far Cry 3 draws on top of its HDR scene through a 4x surface of half the size over the same EDRAM: each sample
    /// there is a pixel of the scene. Such a draw goes to the scene's image, with the viewport scaled by the factor
    /// returned.
    fn redirect_to_alias(&mut self, st: &State, colour: &mut Cols, depth: &mut Option<u32>) -> (u32, u32) {
        let rt = st.render_targets[0];
        if self.r.tiling.is_some() || colour.n != 1 || colour.k[0] != rt {
            return (1, 1);
        }
        let want = View::of(&decode::read_surface_header(rt));
        if want.samples == 1 {
            return (1, 1);
        }
        let Some((w, scale)) = self.edram_source(rt, want) else { return (1, 1) };
        let (i, o) = (&self.images[&w.key], &self.images[&rt]);
        let same_format = i.format == o.format && w.view.float_10() == want.float_10();
        if !same_format || (i.width, i.height) != (o.width * scale.0, o.height * scale.1) || self.r.drawn.get(&w.key) != Some(&crate::native::frame()) {
            return (1, 1);
        }
        let size = (i.width, i.height);
        colour.k[0] = w.key;
        *depth = (st.depth != 0 && self.images.get(&st.depth).is_some_and(|d| d.samples == 1 && (d.width, d.height) == size)).then_some(st.depth);
        scale
    }

    /// `Resolve(flags)`: a colour surface (`D3DRESOLVE_RENDERTARGET0..3` = index 0..3 in the low two bits), or the
    /// depth surface when `D3DRESOLVE_DEPTHSTENCIL` (4) is set, from the source rectangle (or the destination's
    /// extent) into `dest`, converting formats when they differ.
    pub fn resolve(&mut self, st: &State, flags: u32, dest: u32, src: Option<Rect>, at: (u32, u32)) -> Result<(), String> {
        self.changing_target(dest, |me| me.record_resolve(st, flags, dest, src, at))
    }

    /// Runs a Resolve into `dest`, and forgets the remembered sampler slots if it changes what they depend on: the
    /// same Resolves of the same targets, frame after frame, do not.
    fn changing_target(&mut self, dest: u32, f: impl FnOnce(&mut Gpu) -> Result<(), String>) -> Result<(), String> {
        let state = |me: &Gpu| {
            (dest != 0).then(|| {
                let image = me.images.get(&dest).map(|i| (i.resolved, i.resolve_exp, i.float_bits));
                let by_base = me.r.resolved_base.get(&decode::read_texture_header(dest).base).copied();
                (image, by_base, me.r.depth_resolved.get(&dest).copied(), me.r.float_dest.contains(&dest))
            })
        };
        let before = state(self);
        let result = f(self);
        if state(self) != before {
            self.r.tex.changed();
        }
        result
    }

    fn record_resolve(&mut self, st: &State, flags: u32, dest: u32, src: Option<Rect>, at: (u32, u32)) -> Result<(), String> {
        if crate::passes::active() {
            self.pass_flush();
            eprintln!("[pass] resolve flags {flags:#x} dest {dest:#x} rect {src:?} at {at:?} targets {:x?}", st.render_targets);
        }
        self.ensure_recording()?;
        self.end_rendering();
        if dest == 0 {
            return Ok(());
        }
        if flags & 0x4 != 0 {
            if self.r.tiling.is_some() {
                self.target_keys(st)?;
                return self.resolve_depth(TILE_DEPTH, dest, src, at);
            }
            if st.depth == 0 {
                return Err("depth resolve without a depth surface".into());
            }
            self.surface_image(st.depth, true)?;
            return self.resolve_depth(st.depth, dest, src, at);
        }
        let (c, _) = self.target_keys(st)?;
        let idx = (flags & 3) as usize;
        if idx >= c.n {
            return Err(format!("resolve of render target {idx}, only {} bound", c.n));
        }
        let mut from = c.k[idx];
        if crate::native::log_frame() && from < 0xFFFF_0000 {
            let i = &self.images[&from];
            eprintln!("[gpu]    resolve source {from:#x} {}x{} drawn {} edram writer {:?}", i.width, i.height, self.r.drawn.get(&from) == Some(&crate::native::frame()), self.r.edram_writer.get(&(i.width, i.height, i.samples)));
        }
        // EDRAM aliasing: Far Cry 3 resolves through surface objects it never draws to, over the memory of another one
        // (its HDR scene through a 4x surface of half the size, to downsample it, and through a 2_10_10_10 one, to
        // keep the bits of its 7e3 floats). What they hold is what was last drawn at their EDRAM base and pitch.
        let mut scale = (1, 1);
        let mut float_bits = false;
        if from < 0xFFFF_0000 && self.r.drawn.get(&from) != Some(&crate::native::frame()) {
            let want = View::of(&decode::read_surface_header(from));
            if let Some((w, f)) = self.edram_source(from, want) {
                scale = f;
                float_bits = want.unorm_10() && w.view.float_10();
                from = w.key;
            } else {
                // last resort: a surface of the same size
                let i = &self.images[&from];
                if let Some(&w) = self.r.edram_writer.get(&(i.width, i.height, i.samples)) {
                    if self.images.contains_key(&w) {
                        from = w;
                    }
                }
            }
        }
        if crate::passes::active() {
            self.pass_resolve_source(c.k[idx], from, scale, float_bits);
        }
        let src_float = matches!(self.images[&from].format, vk::Format::R16_SFLOAT | vk::Format::R16G16_SFLOAT | vk::Format::R16G16B16A16_SFLOAT | vk::Format::R32G32B32A32_SFLOAT);
        if src_float && crate::res::float_texture_format(decode::read_texture_header(dest).format).is_some() {
            self.r.float_dest.insert(dest);
        }
        if scale == (1, 1) {
            self.copy_to_texture(from, dest, src, at)?;
        } else {
            self.downsample_to_texture(from, dest, src, at, scale)?;
        }
        if let Some(i) = self.images.get_mut(&dest) {
            i.resolve_exp = resolve_exponent(flags);
            i.float_bits = float_bits;
        }
        self.write_back(from, dest, src, at, resolve_exponent(flags))
    }

    /// Copies a colour Resolve into the destination's guest memory, as the console's GPU does, when the CPU reads it
    /// (found by watching the memory after the first resolves). The pending GPU work is waited for, so the texels are in
    /// memory before Direct3D publishes the fence that follows the Resolve.
    fn write_back(&mut self, from: u32, dest: u32, rect: Option<Rect>, at: (u32, u32), exp: i32) -> Result<(), String> {
        let t = decode::read_texture_header(dest);
        let Some(bpb) = decode::texel_bytes(t.format) else { return Ok(()) };
        let pitch = t.pitch.max(t.width);
        let len = if t.tiled { tiling::tiled_size(pitch, t.height, bpb) } else { pitch as usize * t.height as usize * bpb as usize } as u32;
        let phys = mem::physical_address(t.base);
        if t.dimension != 1 || !runtime::watch::watchable(phys, len) {
            return Ok(());
        }
        let key = (t.base, t.width, t.height, t.format);
        let state = match self.r.cpu_readers.get(&key).copied().unwrap_or(CpuReader::Watched(0)) {
            CpuReader::Watched(_) if runtime::watch::was_read(phys) => {
                eprintln!("[gpu] the CPU reads the Resolve target at {:#x} ({}x{} format {} tiled {} endian {} exponent {exp})", t.base, t.width, t.height, t.format, t.tiled, t.endian);
                CpuReader::Reads
            }
            CpuReader::Watched(n) if n < CPU_WATCH_RESOLVES => {
                runtime::watch::arm(phys, len);
                CpuReader::Watched(n + 1)
            }
            CpuReader::Watched(_) => {
                runtime::watch::disarm(phys);
                CpuReader::Ignores
            }
            known => known,
        };
        self.r.cpu_readers.insert(key, state);
        if !matches!(state, CpuReader::Reads) {
            return Ok(());
        }
        // Only the float formats whose Vulkan texels are the guest's own, with no exponent bias to apply.
        let same_layout = matches!((t.format, self.images[&dest].format), (30, vk::Format::R16_SFLOAT) | (31, vk::Format::R16G16_SFLOAT) | (32, vk::Format::R16G16B16A16_SFLOAT) | (36, vk::Format::R32_SFLOAT) | (37, vk::Format::R32G32_SFLOAT) | (38, vk::Format::R32G32B32A32_SFLOAT));
        if !same_layout || exp != 0 {
            crate::native::warn_once(&format!("write back of a Resolve read by the CPU not handled: format {} as {:?}, exponent {exp}", t.format, self.images[&dest].format));
            return Ok(());
        }
        let (sw, sh, dw, dh) = (self.images[&from].width, self.images[&from].height, self.images[&dest].width, self.images[&dest].height);
        let (_, _, w, h) = clip_rect(rect, (sw, sh), (dw, dh), at);
        if w == 0 || h == 0 {
            return Ok(());
        }
        let size = w as usize * h as usize * bpb as usize;
        let off = self.ring_alloc(size, 16)?;
        self.transition(dest, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        let region = vk::BufferImageCopy::default()
            .buffer_offset(off as u64)
            .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 })
            .image_offset(vk::Offset3D { x: at.0 as i32, y: at.1 as i32, z: 0 })
            .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
        let to_host = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ);
        let ring = self.r.ring;
        // SAFETY: recording outside a rendering instance, layout set above, region inside the ring.
        unsafe {
            self.device.cmd_copy_image_to_buffer(self.cmd, self.images[&dest].image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ring, &[region]);
            self.device.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &[to_host], &[], &[]);
        }
        // The ring of the slot the copy is recorded in: submitting moves on to the next one.
        let texels = self.ring_slice(off, size).as_ptr();
        self.submit_chunk()?;
        self.wait_all_submitted()?;
        // SAFETY: the copy has completed and nothing records into that slot's ring before it comes round again.
        let texels = unsafe { std::slice::from_raw_parts(texels, size) };
        // SAFETY: the texture's memory, checked above to lie inside physical memory.
        let guest = unsafe { std::slice::from_raw_parts_mut(mem::ptr(mem::physical_to_view(phys, 0)), len as usize) };
        tiling::store_2d(texels, guest, (at.0, at.1, w, h), bpb, pitch, t.tiled, t.endian);
        Ok(())
    }

    /// Depth read-back: the depth aspect copied through the ring into a texture of 32-bit floats.
    fn resolve_depth(&mut self, depth: u32, dest: u32, rect: Option<Rect>, at: (u32, u32)) -> Result<(), String> {
        self.texture_image(dest)?;
        let (dw, dh, dfmt) = {
            let d = &self.images[&dest];
            (d.width, d.height, d.format)
        };
        let (sw, sh, sfmt, samples, simg) = {
            let s = &self.images[&depth];
            (s.width, s.height, s.format, s.samples, s.image)
        };
        if dfmt != vk::Format::R32_SFLOAT || sfmt != vk::Format::D32_SFLOAT_S8_UINT || samples > 1 {
            return Err(format!("depth resolve {depth:#x} {sfmt:?} x{samples} into {dest:#x} {dfmt:?} not handled"));
        }
        let (l, tp, w, h) = clip_rect(rect, (sw, sh), (dw, dh), at);
        if w == 0 || h == 0 {
            return Ok(());
        }
        let off = self.ring_alloc(w as usize * h as usize * 4, 16)?;
        // The stencil bytes go to an R8 image of their own (a 8_8_8_8 header over this memory reads them as blue); without
        // one the alias keeps reading the depth floats.
        let stencil = self.stencil_image(dest, dw, dh).and_then(|a| self.ring_alloc(w as usize * h as usize, 16).ok().map(|o| (a, o)));
        self.transition(depth, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        self.transition(dest, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        if let Some((a, _)) = stencil {
            self.transition(a, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        }
        let layers = |a| vk::ImageSubresourceLayers { aspect_mask: a, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let down = vk::BufferImageCopy::default()
            .buffer_offset(off as u64)
            .image_subresource(layers(vk::ImageAspectFlags::DEPTH))
            .image_offset(vk::Offset3D { x: l as i32, y: tp as i32, z: 0 })
            .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
        let up = vk::BufferImageCopy::default()
            .buffer_offset(off as u64)
            .image_subresource(layers(vk::ImageAspectFlags::COLOR))
            .image_offset(vk::Offset3D { x: at.0 as i32, y: at.1 as i32, z: 0 })
            .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
        let dimg = self.images[&dest].image;
        let ring = self.r.ring;
        let barrier = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::MEMORY_WRITE).dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
        // SAFETY: recording outside a rendering instance, layouts set above, regions inside the ring.
        unsafe {
            self.device.cmd_copy_image_to_buffer(self.cmd, simg, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ring, &[down]);
            if let Some((_, so)) = stencil {
                let sdown = down.buffer_offset(so as u64).image_subresource(layers(vk::ImageAspectFlags::STENCIL));
                self.device.cmd_copy_image_to_buffer(self.cmd, simg, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ring, &[sdown]);
            }
            self.device.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[barrier], &[], &[]);
            self.device.cmd_copy_buffer_to_image(self.cmd, ring, dimg, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[up]);
            if let Some((a, so)) = stencil {
                let sup = up.buffer_offset(so as u64);
                self.device.cmd_copy_buffer_to_image(self.cmd, ring, self.images[&a].image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[sup]);
            }
        }
        self.note_resolved(dest);
        if let Some((a, _)) = stencil {
            self.r.depth_resolved.insert(dest, (a, true));
        }
        Ok(())
    }

    /// The R8 stencil image of depth resolve target `dest` (created on first use), or `None` when it cannot be had.
    fn stencil_image(&mut self, dest: u32, w: u32, h: u32) -> Option<u32> {
        let key = match self.r.depth_resolved.get(&dest) {
            Some(&(k, _)) => k,
            None => {
                let k = self.r.next_stencil_key;
                self.r.next_stencil_key += 1;
                k
            }
        };
        match self.ensure_image(key, w, h, vk::Format::R8_UNORM, Kind::Texture { tiled: false, format: 2, volume: false, cube: false }) {
            Ok(_) => {
                self.r.depth_resolved.entry(dest).or_insert((key, false));
                Some(key)
            }
            Err(e) => {
                crate::native::warn_once(&format!("stencil image of {dest:#x}: {e}"));
                None
            }
        }
    }

    /// EDRAM alias colour -> depth/stencil (see [`edram_alias`]): the red channel of colour surface `col` becomes the
    /// stencil of depth surface `depth`, and with `from_depth` the depth too, copied from the depth resolve target `src`.
    fn report_edram_alias(&mut self, col: u32, depth: u32, src: u32, from_depth: bool) -> Result<(), String> {
        self.end_rendering();
        let (cw, ch, cs) = {
            let i = &self.images[&col];
            (i.width, i.height, i.samples)
        };
        let (dw, dh, ds, dfmt) = {
            let i = &self.images[&depth];
            (i.width, i.height, i.samples, i.format)
        };
        let (kw, kh) = {
            let i = &self.images[&src];
            (i.width, i.height)
        };
        if cs > 1 || ds > 1 || dfmt != vk::Format::D32_SFLOAT_S8_UINT {
            return Err(format!("edram alias {col:#x} -> {depth:#x} not handled ({cs}x/{ds}x samples, {dfmt:?})"));
        }
        let (mut w, mut h) = (cw.min(dw), ch.min(dh));
        if from_depth {
            (w, h) = (w.min(kw), h.min(kh));
        }
        self.ensure_image(ALIAS_TMP, cw, ch, vk::Format::R8_UNORM, Kind::Colour { samples: 1 })?;
        let soff = self.ring_alloc(w as usize * h as usize, 16)?;
        let doff = if from_depth { Some(self.ring_alloc(w as usize * h as usize * 4, 16)?) } else { None };
        self.transition(col, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        self.transition(ALIAS_TMP, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let layers = |a| vk::ImageSubresourceLayers { aspect_mask: a, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let blits: Vec<vk::ImageBlit> = edram_half_tiles(w)
            .into_iter()
            .map(|(from, to, n)| {
                let strip = |x: u32| [vk::Offset3D { x: x as i32, y: 0, z: 0 }, vk::Offset3D { x: (x + n) as i32, y: h as i32, z: 1 }];
                vk::ImageBlit { src_subresource: layers(vk::ImageAspectFlags::COLOR), src_offsets: strip(from), dst_subresource: layers(vk::ImageAspectFlags::COLOR), dst_offsets: strip(to) }
            })
            .collect();
        // SAFETY: recording outside a rendering instance, layouts set above.
        unsafe { self.device.cmd_blit_image(self.cmd, self.images[&col].image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, self.images[&ALIAS_TMP].image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &blits, vk::Filter::NEAREST) };
        self.transition(ALIAS_TMP, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        if from_depth {
            self.transition(src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        }
        self.transition(depth, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let extent = vk::Extent3D { width: w, height: h, depth: 1 };
        let region = |off: usize, a| vk::BufferImageCopy::default().buffer_offset(off as u64).image_subresource(layers(a)).image_extent(extent);
        let (tmp, kimg, dimg, ring) = (self.images[&ALIAS_TMP].image, self.images[&src].image, self.images[&depth].image, self.r.ring);
        let barrier = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::MEMORY_WRITE).dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
        // SAFETY: recording outside a rendering instance, layouts set above, regions inside the ring.
        unsafe {
            self.device.cmd_copy_image_to_buffer(self.cmd, tmp, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ring, &[region(soff, vk::ImageAspectFlags::COLOR)]);
            if let Some(o) = doff {
                self.device.cmd_copy_image_to_buffer(self.cmd, kimg, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ring, &[region(o, vk::ImageAspectFlags::COLOR)]);
            }
            self.device.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[barrier], &[], &[]);
            self.device.cmd_copy_buffer_to_image(self.cmd, ring, dimg, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region(soff, vk::ImageAspectFlags::STENCIL)]);
            if let Some(o) = doff {
                self.device.cmd_copy_buffer_to_image(self.cmd, ring, dimg, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region(o, vk::ImageAspectFlags::DEPTH)]);
            }
        }
        if crate::native::log_frame() {
            eprintln!("[gpu]    edram alias: colour {col:#x} -> stencil{} of {depth:#x} ({w}x{h})", if from_depth { "+depth" } else { "" });
        }
        Ok(())
    }

    fn copy_to_texture(&mut self, src_key: u32, dest: u32, rect: Option<Rect>, at: (u32, u32)) -> Result<(), String> {
        self.texture_image(dest)?;
        let (dw, dh, dfmt) = {
            let d = &self.images[&dest];
            (d.width, d.height, d.format)
        };
        let (sw, sh, sfmt, simg) = {
            let s = &self.images[&src_key];
            (s.width, s.height, s.format, s.image)
        };
        let (l, tp, w, h) = clip_rect(rect, (sw, sh), (dw, dh), at);
        if w == 0 || h == 0 {
            return Ok(());
        }
        if sfmt != dfmt {
            return self.blit_to_texture(src_key, dest, (l, tp, w, h), at, (1, 1));
        }
        self.transition(src_key, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        self.transition(dest, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let region = vk::ImageCopy {
            src_subresource: layers,
            src_offset: vk::Offset3D { x: l as i32, y: tp as i32, z: 0 },
            dst_subresource: layers,
            dst_offset: vk::Offset3D { x: at.0 as i32, y: at.1 as i32, z: 0 },
            extent: vk::Extent3D { width: w, height: h, depth: 1 },
        };
        let dimg = self.images[&dest].image;
        // SAFETY: recording outside a rendering instance, layouts set above.
        unsafe {
            if self.images[&src_key].samples > 1 {
                // The destination is single-sample: the hardware's resolve averages the samples of each pixel.
                let r = vk::ImageResolve { src_subresource: region.src_subresource, src_offset: region.src_offset, dst_subresource: region.dst_subresource, dst_offset: region.dst_offset, extent: region.extent };
                self.device.cmd_resolve_image(self.cmd, simg, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dimg, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[r]);
            } else {
                self.device.cmd_copy_image(self.cmd, simg, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dimg, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
            }
        }
        self.note_resolved(dest);
        Ok(())
    }

    /// Resolve through a multisampled view of a single-sample image: `scale` of its pixels are the samples of one
    /// destination pixel, averaged by a linear blit.
    fn downsample_to_texture(&mut self, src_key: u32, dest: u32, rect: Option<Rect>, at: (u32, u32), scale: (u32, u32)) -> Result<(), String> {
        self.texture_image(dest)?;
        let (sw, sh) = (self.images[&src_key].width / scale.0, self.images[&src_key].height / scale.1);
        let (dw, dh) = (self.images[&dest].width, self.images[&dest].height);
        let (l, tp, w, h) = clip_rect(rect, (sw, sh), (dw, dh), at);
        if w == 0 || h == 0 {
            return Ok(());
        }
        self.blit_to_texture(src_key, dest, (l, tp, w, h), at, scale)
    }

    /// Resolve with a conversion (`sfmt` differs from the texture's): a nearest-neighbour blit, after a
    /// multisample resolve into a single-sample copy when needed.
    fn blit_to_texture(&mut self, src_key: u32, dest: u32, (l, tp, w, h): (u32, u32, u32, u32), (dx, dy): (u32, u32), (fx, fy): (u32, u32)) -> Result<(), String> {
        let (sfmt, dfmt, samples, (sw, sh)) = {
            let (s, d) = (&self.images[&src_key], &self.images[&dest]);
            (s.format, d.format, s.samples, (s.width, s.height))
        };
        for f in [sfmt, dfmt] {
            // SAFETY: valid instance and physical device.
            let p = unsafe { self.instance.get_physical_device_format_properties(self.phys, f) };
            let need = if f == sfmt { vk::FormatFeatureFlags::BLIT_SRC } else { vk::FormatFeatureFlags::BLIT_DST };
            if !p.optimal_tiling_features.contains(need) {
                return Err(format!("resolve {src_key:#x} {sfmt:?} into {dest:#x} {dfmt:?}: blit not supported"));
            }
        }
        let mut src = src_key;
        if samples > 1 {
            self.ensure_image(RESOLVE_TMP, sw, sh, sfmt, Kind::Colour { samples: 1 })?;
            self.transition(src_key, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            self.transition(RESOLVE_TMP, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
            let r = vk::ImageResolve { src_subresource: layers, src_offset: vk::Offset3D::default(), dst_subresource: layers, dst_offset: vk::Offset3D::default(), extent: vk::Extent3D { width: sw, height: sh, depth: 1 } };
            // SAFETY: recording outside a rendering instance, layouts set above.
            unsafe { self.device.cmd_resolve_image(self.cmd, self.images[&src_key].image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, self.images[&RESOLVE_TMP].image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[r]) };
            src = RESOLVE_TMP;
        }
        self.transition(src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        self.transition(dest, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let off = |x: u32, y: u32| vk::Offset3D { x: x as i32, y: y as i32, z: 1 };
        let blit = vk::ImageBlit {
            src_subresource: layers,
            src_offsets: [vk::Offset3D { x: (l * fx) as i32, y: (tp * fy) as i32, z: 0 }, off((l + w) * fx, (tp + h) * fy)],
            dst_subresource: layers,
            dst_offsets: [vk::Offset3D { x: dx as i32, y: dy as i32, z: 0 }, off(dx + w, dy + h)],
        };
        // SAFETY: recording outside a rendering instance, layouts set above.
        unsafe {
            self.device.cmd_blit_image(self.cmd, self.images[&src].image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, self.images[&dest].image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], if (fx, fy) == (1, 1) { vk::Filter::NEAREST } else { vk::Filter::LINEAR });
        }
        self.note_resolved(dest);
        Ok(())
    }

    /// Marks texture `dest` as holding rendered pixels and records which memory it stands for.
    fn note_resolved(&mut self, dest: u32) {
        let img = self.images.get_mut(&dest).unwrap();
        img.resolved = true;
        img.resolve_exp = 0;
        img.float_bits = false;
        if let Some(e) = self.r.depth_resolved.get_mut(&dest) {
            e.1 = false;
        }
        let base = decode::read_texture_header(dest).base;
        if crate::native::log_frame() {
            eprintln!("[gpu]    resolved dest {dest:#x} base {base:#x}");
        }
        self.r.resolved_base.insert(base, dest);
        if crate::passes::active() {
            eprintln!("[pass] resolved into {dest:#x} base {base:#x}");
            self.pass_image(dest, "resolve");
        }
    }

    /// The 1x1 (and 1x1x1) white fallback images, created on first use.
    fn dummy(&mut self) -> Result<(), String> {
        if self.images.contains_key(&DUMMY_CUBE) {
            return Ok(());
        }
        for (key, volume, cube) in [(DUMMY, false, false), (DUMMY_3D, true, false), (DUMMY_CUBE, false, true)] {
            self.ensure_image_3d(key, (1, 1, if cube { 6 } else { 1 }), vk::Format::R8G8B8A8_UNORM, Kind::Texture { tiled: true, format: 6, volume, cube })?;
            self.end_rendering();
            self.transition(key, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            let sub = vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: if cube { 6 } else { 1 } };
            // SAFETY: recording, image in TRANSFER_DST.
            unsafe { self.device.cmd_clear_color_image(self.cmd, self.images[&key].image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &vk::ClearColorValue { float32: [1.0; 4] }, &[sub]) };
        }
        Ok(())
    }

    /// The mip levels of a CPU-filled texture that can be read from guest memory (level 0 first): the whole chain the
    /// fetch constant announces (`mip_max`) for tiled, packed, power-of-two 2D DXT textures (see `tiling::mip_chain`), else
    /// the base level alone. `WN_NO_MIPS=1` keeps the base level only.
    fn mip_levels(&mut self, f: &TextureFetch) -> Option<std::sync::Arc<Vec<tiling::MipLevel>>> {
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if f.dimension != 1 || !f.tiled || !f.packed_mips || f.mip_max == 0 || f.mip_base == 0 || *OFF.get_or_init(|| std::env::var_os("WN_NO_MIPS").is_some()) {
            return None;
        }
        let key = (f.width, f.height, f.format, f.mip_max);
        let chain = self.r.mip_chains.entry(key).or_insert_with(|| {
            let (bw, bh, bpb) = tiling::block_info(f.format)?;
            tiling::mip_chain(f.width, f.height, bw, bh, bpb, f.mip_max + 1).filter(|c| c.len() > 1).map(std::sync::Arc::new)
        });
        chain.clone()
    }

    /// Uploads a texture the guest filled (linear or tiled, 2D or volume) when its bytes changed (hash, taken only
    /// when its memory was written), leaving it in
    /// TRANSFER_DST. A 2D texture reads every mip level `mip_levels` knows the layout of, else the base level only.
    fn upload_cpu_texture(&mut self, obj: u32, f: &TextureFetch) -> Result<(), String> {
        let (bw, bh, bpb) = tiling::block_info(f.format).ok_or_else(|| format!("texture {obj:#x}: unknown texel size of format {}", f.format))?;
        let volume = f.dimension == 2;
        let cube = f.dimension == 3;
        let (wb, hb, d) = (f.width.div_ceil(bw), f.height.div_ceil(bh), if volume { f.depth } else if cube { 6 } else { 1 });
        let out_len = wb as usize * hb as usize * d as usize * bpb as usize;
        if out_len > (RING_SIZE / 2) {
            return Err(format!("texture {obj:#x}: {}x{}x{} format {} (pitch {}, dimension {}) is implausible, not uploaded", f.width, f.height, d, f.format, f.pitch, f.dimension));
        }
        // Small textures with a packed mip chain keep the base level 16 texels in, linear ones too.
        let origin = if f.packed_mips && (f.tiled || !(volume || cube)) { tiling::packed_base_offset(f.width, f.height, bw, bh) } else { (0, 0) };
        let pitch_b = (f.pitch / bw).max(wb);
        let slice_rows = hb.next_multiple_of(32);
        // Cube faces follow each other in the base region, `face_stride` bytes apart: the face's size rounded
        // up to 4 KiB (Xenia `texture_util.cc`, `array_slice_stride_bytes` aligned to
        // `kTextureSubresourceAlignmentBytes`).
        let face_len = if f.tiled { tiling::tiled_size(wb + origin.0, hb + origin.1, bpb) } else { ((hb as usize - 1) * pitch_b as usize + wb as usize) * bpb as usize };
        let face_stride = if f.tiled { tiling::tiled_size((wb + origin.0).max(pitch_b), hb + origin.1, bpb) } else { slice_rows as usize * pitch_b as usize * bpb as usize }.next_multiple_of(4096);
        let src_len = if cube {
            face_stride * 5 + face_len
        } else if f.tiled && volume {
            tiling::tiled_size_3d(wb, hb, d, bpb)
        } else if f.tiled {
            tiling::tiled_size(wb + origin.0, hb + origin.1, bpb)
        } else {
            (((d as usize - 1) * slice_rows as usize + (origin.1 + hb) as usize - 1) * pitch_b as usize + (origin.0 + wb) as usize) * bpb as usize
        };
        let chain = if cube || volume { None } else { self.mip_levels(f) };
        let levels = chain.as_ref().map_or(1, |c| c.len());
        // The tail of the chain may sit in the base's own tiles, beyond what level 0 alone addresses.
        let src_len = chain.as_ref().map_or(src_len, |c| c.iter().filter(|l| l.in_base).map(|l| l.end(bpb)).fold(src_len, usize::max));
        // D3D stores the guest address of the data (a physical view) in the base field.
        let addr = if f.base >= 0xA000_0000 { f.base } else { mem::physical_to_view(f.base, 0) };
        let src = guest_bytes(addr, src_len);
        let mip_len = chain.as_ref().map_or(0, |c| c.iter().filter(|l| !l.in_base).map(|l| l.end(bpb)).max().unwrap_or(0));
        let mip_addr = if f.mip_base >= 0xA000_0000 { f.mip_base } else { mem::physical_to_view(f.mip_base, 0) };
        let mip_src = guest_bytes(mip_addr, mip_len);
        let desc = [pitch_b, addr, mip_addr, src_len as u32, mip_len as u32, f.width, f.height, d, f.format | (f.endian << 8) | (f.dimension << 12) | (u32::from(f.tiled) << 16) | (u32::from(f.packed_mips) << 17) | ((levels as u32) << 18)];
        let frame = crate::native::frame();
        let tracking = self.r.tex.enabled;
        if let Some(e) = self.r.tex.cpu.get_mut(&obj).filter(|e| e.desc == desc) {
            if tracking && e.clean() {
                texcache::count(texcache::CLEAN);
                return Ok(());
            }
            // Hashing a large texture costs more than a draw's whole recording, and the game fills textures between
            // frames: one check per frame (small textures, which UI code may rewrite between draws, are always checked).
            if src_len + mip_len > 0x4000 && e.checked == frame {
                return Ok(());
            }
        }
        // Track first, read afterwards: a write that comes in between then changes a generation.
        let epoch = watch::epoch();
        let mut granules = Vec::new();
        if tracking {
            let range = |a: u32, len: usize| mem::in_physical_views(a, len).then(|| watch::granules(mem::physical_address(a), len as u32)).flatten();
            let list = range(addr, src_len).and_then(|base| {
                let mut list: Vec<u16> = base.collect();
                if mip_len > 0 {
                    list.extend(range(mip_addr, mip_len)?);
                    list.sort_unstable();
                    list.dedup();
                }
                Some(list)
            });
            // Nothing is appended for memory written too often: it is hashed as before.
            if let Some(list) = list {
                watch::track(&list, &mut granules);
            }
        }
        texcache::count(texcache::HASHED);
        let hash = hash_bytes(src) ^ if mip_len > 0 { hash_bytes(mip_src).rotate_left(17) } else { 0 };
        if let Some(e) = self.r.tex.cpu.get_mut(&obj).filter(|e| e.desc == desc && e.hash == hash) {
            (e.granules, e.epoch, e.checked) = (granules, epoch, frame);
            return Ok(());
        }
        // Endianness is a property of the memory words: swap first, then rearrange.
        let mut words = vec![0u8; src_len];
        swap_copy(&mut words, src, f.endian);
        // Level n >= 1 follows level 0 in the upload, each at a 16-byte aligned offset.
        let mut level_out: Vec<(usize, &tiling::MipLevel)> = Vec::new();
        let mut total = out_len;
        if let Some(c) = &chain {
            for l in &c[1..] {
                total = total.next_multiple_of(16);
                level_out.push((total, l));
                total += l.wb as usize * l.hb as usize * bpb as usize;
            }
        }
        if total > RING_SIZE / 2 {
            return Err(format!("texture {obj:#x}: {}x{} format {} with {levels} mip levels needs {total} bytes, not uploaded", f.width, f.height, f.format));
        }
        let off = self.ring_alloc(total, 16)?;
        RING_BYTES[1].fetch_add(total as u64, std::sync::atomic::Ordering::Relaxed);
        let dst_all = self.ring_slice(off, total);
        let (dst, dst_mips) = dst_all.split_at_mut(out_len);
        if !level_out.is_empty() {
            let mut mip_words = vec![0u8; mip_len];
            swap_copy(&mut mip_words, mip_src, f.endian);
            for (at, l) in &level_out {
                let len = l.wb as usize * l.hb as usize * bpb as usize;
                let region: &[u8] = if l.in_base { &words } else { &mip_words };
                tiling::untile_2d_in(&region[l.offset.min(region.len())..], &mut dst_mips[at - out_len..at - out_len + len], l.wb, l.hb, bpb, l.origin, l.aligned_w);
            }
        }
        if cube {
            let face_out = wb as usize * hb as usize * bpb as usize;
            for face in 0..6 {
                let src_face = &words[face * face_stride..];
                let dst_face = &mut dst[face * face_out..(face + 1) * face_out];
                if f.tiled {
                    tiling::untile_2d(src_face, dst_face, wb, hb, bpb, origin);
                } else {
                    tiling::linear_3d(src_face, dst_face, (wb, hb, 1), pitch_b, slice_rows, bpb);
                }
            }
        } else if f.tiled && volume {
            tiling::untile_3d(&words, dst, (wb, hb, d), bpb);
        } else if f.tiled {
            tiling::untile_2d(&words, dst, wb, hb, bpb, origin);
        } else {
            let from = (origin.1 * pitch_b + origin.0) as usize * bpb as usize;
            tiling::linear_3d(&words[from..], dst, (wb, hb, d), pitch_b, slice_rows, bpb);
        }
        self.end_rendering();
        self.transition(obj, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let mut regions = vec![vk::BufferImageCopy::default()
            .buffer_offset(off as u64)
            .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: if cube { 6 } else { 1 } })
            .image_extent(vk::Extent3D { width: f.width, height: f.height, depth: if cube { 1 } else { d } })];
        for (n, (at, l)) in level_out.iter().enumerate() {
            regions.push(
                vk::BufferImageCopy::default()
                    .buffer_offset((off + at) as u64)
                    .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: n as u32 + 1, base_array_layer: 0, layer_count: 1 })
                    .image_extent(vk::Extent3D { width: l.width, height: l.height, depth: 1 }),
            );
        }
        // The image was created with the level count the draw asked for: never write a level it lacks.
        let have = self.images[&obj].levels as usize;
        regions.truncate(have.max(1));
        // SAFETY: recording, image in TRANSFER_DST, regions inside the ring.
        unsafe { self.device.cmd_copy_buffer_to_image(self.cmd, self.r.ring, self.images[&obj].image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions) };
        self.r.tex.serial += 1;
        let serial = self.r.tex.serial;
        self.r.tex.cpu.insert(obj, CpuTex { desc, hash, serial, granules, epoch, checked: frame });
        Ok(())
    }

    /// How the shader must treat what it samples from image `key` through fetch constant `fc`: whether the view
    /// is the SNORM twin of the image's format, and the slot's sampling word (`xenos::glsl::TEXTURE_WORDS_BASE`).
    ///
    /// The fetch constant's signs belong to the texture's components, but the view's swizzle already reorders them,
    /// so the word holds the sign of each component the shader receives (constants 0/1 of the swizzle: unsigned).
    /// `swizzled` is false for an image written by a Resolve, which holds the shader's output as it was (a gamma
    /// target is not encoded on write here, so decoding it on read would darken it twice): no sign is applied to it.
    /// Floating-point and depth formats are not converted either. Signed (1) components use the SNORM view when
    /// every component the shader receives is signed and the format has a twin, else they are read unsigned.
    /// The exponent adjust applies to every format, on top of the bias of the Resolve that wrote the image.
    fn sampling_word(&mut self, key: u32, fc: &TextureFetch, swizzled: bool) -> (bool, u32) {
        let img = &self.images[&key];
        let bias = if img.resolved { img.resolve_exp } else { 0 };
        let mut exp = ((fc.exp_adjust + bias).clamp(-32, 31) as u32 & 63) << 8;
        if img.resolved && img.float_bits {
            exp |= xenos::glsl::TEXTURE_FLOAT_BITS;
        }
        let fmt = img.format;
        let fixed_point = !matches!(fmt, vk::Format::R16_SFLOAT | vk::Format::R16G16_SFLOAT | vk::Format::R16G16B16A16_SFLOAT | vk::Format::R32_SFLOAT | vk::Format::R32G32_SFLOAT | vk::Format::R32G32B32A32_SFLOAT);
        if !swizzled || !fixed_point {
            return (false, exp);
        }
        let mut post = [0u8; 4];
        let mut real = 0;
        for (i, p) in post.iter_mut().enumerate() {
            let c = match fc.swizzle[i] {
                c @ 0..=3 => c as usize,
                4 | 5 => continue,
                _ => i,
            };
            *p = fc.sign[c];
            real += 1;
        }
        let signed = post.iter().filter(|&&s| s == 1).count();
        let mut snorm = false;
        if signed > 0 {
            if signed == real && crate::res::snorm_twin(fmt).is_some() {
                snorm = true;
            } else {
                crate::native::warn_once(&format!("a signed texture of format {fmt:?} is read unsigned (mixed signs or no SNORM twin)"));
            }
            for p in post.iter_mut().filter(|p| **p == 1) {
                *p = 0;
            }
        }
        (snorm, post.iter().enumerate().fold(exp, |w, (i, &p)| w | (p as u32) << (2 * i)))
    }

    fn sample_view(&mut self, key: u32, swz: Option<[u8; 4]>, snorm: bool) -> Result<vk::ImageView, String> {
        let mut code = swz.unwrap_or([0, 1, 2, 3]);
        let img = self.images.get_mut(&key).ok_or("no image")?;
        let format = if snorm { crate::res::snorm_twin(img.format).unwrap_or(img.format) } else { img.format };
        if snorm {
            code[0] |= 0x80;
        }
        if let Some(v) = img.views.get(&code) {
            return Ok(*v);
        }
        code[0] &= 0x7F;
        use vk::ComponentSwizzle as C;
        let m = vk::ComponentMapping { r: swizzle(code[0], C::R), g: swizzle(code[1], C::G), b: swizzle(code[2], C::B), a: swizzle(code[3], C::A) };
        let ci = vk::ImageViewCreateInfo::default()
            .image(img.image)
            .view_type(if img.is_volume() { vk::ImageViewType::TYPE_3D } else if img.is_cube() { vk::ImageViewType::CUBE } else { vk::ImageViewType::TYPE_2D })
            .format(format)
            .components(m)
            .subresource_range(vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: img.levels, base_array_layer: 0, layer_count: if img.is_cube() { 6 } else { 1 } });
        // SAFETY: valid image.
        let v = unsafe { self.device.create_image_view(&ci, None) }.map_err(vkerr)?;
        if snorm {
            code[0] |= 0x80;
        }
        img.views.insert(code, v);
        Ok(v)
    }

    /// The sampler of fetch constant `f` over an image of `levels` mip levels: the mip filter (point, linear; base map
    /// = no mips) and the LOD range `mip_min..=mip_max` clipped to the levels present. Samplers are shared by key.
    fn sampler(&mut self, f: &TextureFetch, levels: u32) -> Result<vk::Sampler, String> {
        let flt = |x: Filter| if x == Filter::Point { 0 } else { 1 };
        let top = if f.mip == Filter::BaseMap { 0 } else { f.mip_max.min(levels.saturating_sub(1)) };
        let bottom = f.mip_min.min(top);
        let key = (flt(f.mag), flt(f.min), f.clamp[0] as u32, f.clamp[1] as u32, f.clamp[2] as u32, flt(f.mip), top, bottom);
        if let Some(s) = self.r.samplers.get(&key) {
            return Ok(*s);
        }
        let vf = |x: u32| if x == 0 { vk::Filter::NEAREST } else { vk::Filter::LINEAR };
        let ci = vk::SamplerCreateInfo::default()
            .mag_filter(vf(key.0))
            .min_filter(vf(key.1))
            .mipmap_mode(if key.5 == 0 { vk::SamplerMipmapMode::NEAREST } else { vk::SamplerMipmapMode::LINEAR })
            .address_mode_u(address_mode(f.clamp[0]))
            .address_mode_v(address_mode(f.clamp[1]))
            .address_mode_w(address_mode(f.clamp[2]))
            .min_lod(bottom as f32)
            .max_lod(top as f32);
        // SAFETY: valid device.
        let s = unsafe { self.device.create_sampler(&ci, None) }.map_err(vkerr)?;
        self.r.samplers.insert(key, s);
        Ok(s)
    }

    fn pipeline(&mut self, key: &PipeKey, depth_fmt: Option<vk::Format>) -> Result<vk::Pipeline, String> {
        if let Some(p) = self.r.pipelines.get(key) {
            return Ok(*p);
        }
        count(3);
        if std::env::var_os("WN_PIPE_LOG").is_some() {
            eprintln!("[pipe] {key:?}");
        }
        let vs = self.shaders.get(&key.vs).ok_or("vs")?.module;
        let mut stages = vec![vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main")];
        if key.ps != 0 {
            let ps = self.shaders.get(&key.ps).ok_or("ps")?.module;
            stages.push(vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(ps).name(c"main"));
        }
        let binds: Vec<_> = key.bindings.iter().map(|&(b, s)| vk::VertexInputBindingDescription { binding: b, stride: s, input_rate: vk::VertexInputRate::VERTEX }).collect();
        let attrs: Vec<_> = key.attrs.iter().map(|&(l, b, f, o)| vk::VertexInputAttributeDescription { location: l, binding: b, format: vk::Format::from_raw(f), offset: o }).collect();
        let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&binds).vertex_attribute_descriptions(&attrs);
        let dynamic_vi = self.r.vid.is_some();
        // Strips and fans of 16-bit indices use 0xFFFF as the reset index (Xenos VGT_MULTI_PRIM_IB_RESET_INDX).
        let restart = matches!(vk::PrimitiveTopology::from_raw(key.topology), vk::PrimitiveTopology::TRIANGLE_STRIP | vk::PrimitiveTopology::TRIANGLE_FAN | vk::PrimitiveTopology::LINE_STRIP);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::from_raw(key.topology)).primitive_restart_enable(restart);
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        // PA_SU_SC_MODE_CNTL bit 2 set: clockwise front faces in framebuffer space (checked against the video).
        // The translated vertex shaders negate Y and the viewport is not flipped, so D3D's clip space maps
        // to the framebuffer the way D3D does.
        let (cf, cb, ccw) = key.cull;
        let cull = match (cf, cb) {
            (true, true) => vk::CullModeFlags::FRONT_AND_BACK,
            (true, false) => vk::CullModeFlags::FRONT,
            (false, true) => vk::CullModeFlags::BACK,
            _ => vk::CullModeFlags::NONE,
        };
        let rs = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(cull)
            .front_face(if ccw { vk::FrontFace::CLOCKWISE } else { vk::FrontFace::COUNTER_CLOCKWISE })
            .depth_bias_enable(key.depth_bias)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::from_raw(key.samples));
        let mut ds = vk::PipelineDepthStencilStateCreateInfo::default();
        if let Some((test, write, func)) = key.depth {
            ds = ds.depth_test_enable(test).depth_write_enable(test && write).depth_compare_op(vk::CompareOp::from_raw(func as i32));
        }
        if let Some([f, b]) = key.stencil {
            let face = |(func, fail, zpass, zfail): (u32, u32, u32, u32)| vk::StencilOpState::default()
                .compare_op(vk::CompareOp::from_raw(func as i32))
                .fail_op(stencil_op(fail))
                .pass_op(stencil_op(zpass))
                .depth_fail_op(stencil_op(zfail));
            ds = ds.stencil_test_enable(true).front(face(f)).back(face(b));
        }
        let b = key.blend;
        let enabled = b != 0;
        let att: Vec<_> = key
            .colours[..key.ncolours]
            .iter()
            .enumerate()
            .map(|(i, &(_, m))| {
                let mask = if key.ps == 0 { vk::ColorComponentFlags::empty() } else { vk::ColorComponentFlags::from_raw(m & 0xF) };
                // Only RB_BLENDCONTROL0 is tracked: the other targets of a MRT draw are written unblended.
                let (enabled, b) = if i == 0 { (enabled, b) } else { (false, 0) };
                vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(mask)
            .blend_enable(enabled)
            .src_color_blend_factor(blend_factor(b & 0x1F))
            .color_blend_op(blend_op((b >> 5) & 7))
            .dst_color_blend_factor(blend_factor((b >> 8) & 0x1F))
            .src_alpha_blend_factor(blend_factor((b >> 16) & 0x1F))
            .alpha_blend_op(blend_op((b >> 21) & 7))
            .dst_alpha_blend_factor(blend_factor((b >> 24) & 0x1F))
            })
            .collect();
        let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&att);
        let mut dyns = vec![vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR, vk::DynamicState::STENCIL_REFERENCE, vk::DynamicState::STENCIL_COMPARE_MASK, vk::DynamicState::STENCIL_WRITE_MASK];
        if dynamic_vi {
            dyns.push(vk::DynamicState::VERTEX_INPUT_EXT);
        }
        if key.depth_bias {
            dyns.push(vk::DynamicState::DEPTH_BIAS);
        }
        let dy = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns);
        let cfmt: Vec<vk::Format> = key.colours[..key.ncolours].iter().map(|&(f, _)| vk::Format::from_raw(f)).collect();
        let mut ri = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&cfmt);
        if let Some(d) = depth_fmt {
            ri = ri.depth_attachment_format(d).stencil_attachment_format(d);
        }
        let ci = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .depth_stencil_state(&ds)
            .color_blend_state(&cbs)
            .dynamic_state(&dy)
            .layout(self.r.pipe_layout)
            .push_next(&mut ri);
        // SAFETY: all referenced structures live through the call.
        let p = unsafe { self.device.create_graphics_pipelines(vk::PipelineCache::null(), &[ci], None) }.map_err(|(_, e)| format!("pipeline: {e:?}"))?[0];
        self.r.pipelines.insert(key.clone(), p);
        Ok(p)
    }

    /// Where vertex stream `stream` of a draw lives: guest address of its first byte (the stream's offset included),
    /// stride in bytes, and the bytes the buffer holds from there (0: unknown).
    fn stream_source(&self, st: &State, dev: u32, src: Source, stream: u32, instr_stride: Option<u32>) -> Result<(u32, u32, u32), String> {
        if let Source::UserData { data, stride, count } = src {
            return Ok((data, stride, count.saturating_mul(stride)));
        }
        let s = st.streams[stream as usize % 16];
        // D3D patches fetch instructions only when the stream was set by `SetStreamSource`; a
        // vertex fetch constant the guest wrote itself carries no stride but the instruction's.
        let stride = if s.stride != 0 { s.stride } else { 4 * instr_stride.unwrap_or(0) };
        if s.vb != 0 {
            let vb = decode::read_vertex_buffer(s.vb);
            Ok((vb.address + s.offset, stride, vb.size.saturating_sub(s.offset)))
        } else {
            let fc = dev + layout::current().vertex_fetch0 - 8 * stream;
            let (w0, w1) = (mem::r32(fc), mem::r32(fc + 4));
            if w0 & 3 != 3 || w0 & 0x1FFF_FFFC == 0 {
                return Err(format!("stream {stream} has no vertex buffer ({w0:#x} {w1:#x})"));
            }
            Ok((mem::physical_to_view(w0 & 0x1FFF_FFFC, 0), stride, ((w1 >> 2) & 0xFF_FFFF) * 4))
        }
    }

    /// One draw call of `prim` (Xenos primitive code) with the current state.
    pub fn draw(&mut self, st: &State, dev: u32, prim: u32, src: Source) -> Result<(), String> {
        let mut lap = Lap::new();
        self.ensure_recording()?;
        self.flush_ring_if_high()?;
        if self.r.geom.full() {
            let t0 = std::time::Instant::now();
            // Nothing recorded may still point into the buffer when it is filled again.
            self.submit_chunk()?;
            self.wait_all_submitted()?;
            self.r.geom.clear();
            if crate::native::fps_enabled() {
                eprintln!("[gpu] geometry buffer emptied at frame {} in {:.1} ms", crate::native::frame(), t0.elapsed().as_secs_f64() * 1e3);
            }
        }
        // `WN_DUMP_PASSES`: before anything goes into the ring, since the dump submits the commands.
        let pass = if crate::passes::active() {
            let (c, d) = self.target_keys(st)?;
            let sh = Shadows::read(dev);
            let sig = crate::passes::PassSig {
                colour: c.keys().to_vec(),
                depth: d,
                vs: self.shaders.get(&st.vs_container()).map_or(0, |s| s.address),
                ps: if st.ps == 0 { 0 } else { self.shaders.get(&st.ps_container()).map_or(0, |s| s.address) },
                blend: sh.blend_control0,
                mask: sh.color_mask(),
                depth_control: sh.depth_control,
                stencil_ref_mask: sh.stencil_ref_mask,
            };
            self.pass_draw(sig.clone()).then_some(sig)
        } else {
            None
        };
        let vsh = self.shaders.get(&st.vs_container()).ok_or("vertex shader not loaded")?;
        let vs_addr = vsh.address;
        let vattrs = vsh.meta.vertex_attrs.clone();
        // No pixel shader bound (`SetPixelShader(NULL)`): depth-only pass, nothing is written to the colour target.
        let (ps_addr, samplers) = if st.ps == 0 {
            (0, Default::default())
        } else {
            let psh = self.shaders.get(&st.ps_container()).ok_or_else(|| format!("pixel shader {:#x} (container {:#x}) not loaded", st.ps, st.ps_container()))?;
            (psh.address, psh.meta.samplers.clone())
        };
        // A pass with no colour target (shadow maps: the guest leaves the previous pixel shader bound) gains nothing
        // from a pixel shader that does not export depth, and the GPU would run it for every covered pixel.
        let ps_effect = self.shaders.get(&ps_addr).is_some_and(|p| p.writes_depth);
        let (ps_addr, samplers) = if ps_addr != 0 && !ps_effect && self.target_keys(st).is_ok_and(|(c, _)| c.n == 0) {
            (0, Default::default())
        } else {
            (ps_addr, samplers)
        };
        let elements = st.elements(st.decl).ok_or("no vertex declaration")?;
        let (topology, quad, rect) = match prim {
            1 => (vk::PrimitiveTopology::POINT_LIST, false, false),
            2 => (vk::PrimitiveTopology::LINE_LIST, false, false),
            3 => (vk::PrimitiveTopology::LINE_STRIP, false, false),
            4 => (vk::PrimitiveTopology::TRIANGLE_LIST, false, false),
            5 => (vk::PrimitiveTopology::TRIANGLE_FAN, false, false),
            6 => (vk::PrimitiveTopology::TRIANGLE_STRIP, false, false),
            8 => (vk::PrimitiveTopology::TRIANGLE_LIST, false, true),
            13 => (vk::PrimitiveTopology::TRIANGLE_LIST, true, false),
            p => return Err(format!("primitive type {p}")),
        };

        lap.lap(0);
        // Geometry that has not changed since an earlier draw is already in the cache (`geom`).
        let has_indexed = vattrs.iter().any(|a| a.indexed.is_some());
        let key = if self.r.geom.enabled && !quad && !rect { self.geom_key(st, dev, prim, src, &vattrs, elements) } else { None };
        let mut hit = None;
        // On a miss: (admitted, epoch before tracking, generations of the guest memory about to be read).
        let mut record: Option<(bool, u64, Vec<(u16, u32)>)> = None;
        match key.as_ref().map(|k| (k, self.r.geom.lookup(k))) {
            Some((_, geom::Lookup::Hit(c))) => hit = Some(c),
            Some((k, geom::Lookup::Miss { admit })) => {
                let epoch = watch::epoch();
                let mut seen = Vec::new();
                // Track first, read afterwards: a write that comes in between then changes a generation.
                let tracked = k.ib == 0 || watch::granules(mem::physical_address(k.ib), 2 * k.count).is_some_and(|r| watch::track(&r.collect::<Vec<_>>(), &mut seen));
                record = tracked.then_some((admit, epoch, seen));
            }
            None => {}
        }
        // Vertex range and indices.
        let mut first_min = 0u32;
        let (first_vertex, mut vcount, mut indices): (u32, u32, Option<Vec<u16>>) = match src {
            _ if hit.is_some() => (hit.map_or(0, |c: geom::Cached| c.first_vertex), hit.map_or(0, |c| c.vcount), None),
            Source::Streams { start, count } => (start, count, None),
            Source::UserData { count, .. } => (0, count, None),
            Source::Indexed { start_index, base_vertex, count } => {
                let obj = Self::index_buffer(st, dev);
                if obj == 0 {
                    return Err("no index buffer".into());
                }
                let ib = decode::read_vertex_buffer(obj);
                let a = ib.address + 2 * start_index;
                // The command processor reads `count` indices from the address whatever the object's size field says
                // (Far Cry 3 binds buffers whose header is shorter than the draws that use them), so only an unmapped
                // range stops the draw.
                if count > MAX_INDICES {
                    return Err(format!("index count {count}"));
                }
                // Physical memory is mapped in every view, so it is read in place (a watched page faults and is
                // released); anything else is checked by the kernel first, the address being the guest's word.
                let len = 2 * count as usize;
                let copy;
                let bytes = if mem::in_physical_views(a, len) {
                    guest_bytes(a, len)
                } else {
                    copy = mem::try_read_bytes(a, len).ok_or_else(|| format!("index buffer at {a:#x} not mapped"))?;
                    &copy
                };
                let (idx, min, max) = swap::indices(bytes);
                first_min = u32::from(min);
                let first = (i64::from(min) + i64::from(base_vertex)).max(0) as u32;
                (first, u32::from(max - min) + 1, Some(idx))
            }
        };
        // Draws index sparsely into big shared buffers: upload only the vertices the indices reach (renumbered)
        // rather than the whole min..max range, which cost hundreds of MB of ring per frame.
        // (not when a fetch indexes the stream with a computed register: the guest index must stay recoverable)
        let mut gather: Option<Vec<u32>> = None;
        if let (Some(idx), Source::Indexed { base_vertex, .. }) = (indices.as_mut().filter(|_| !has_indexed), src) {
            let min = idx.iter().copied().filter(|&i| i != 0xFFFF).min().unwrap_or(0) as usize;
            let range = vcount as usize;
            if range > 64 {
                // Bitset of the vertices the indices reach (a draw's range can span a whole shared buffer).
                let mut bits = vec![0u64; range.div_ceil(64)];
                for &i in idx.iter().filter(|&&i| i != 0xFFFF) {
                    let k = i as usize - min;
                    bits[k / 64] |= 1 << (k % 64);
                }
                let used_n: usize = bits.iter().map(|w| w.count_ones() as usize).sum();
                if used_n * 2 < range {
                    let mut rank = vec![0u16; range];
                    let mut used = Vec::with_capacity(used_n);
                    for (w, &word) in bits.iter().enumerate() {
                        let mut m = word;
                        while m != 0 {
                            let k = w * 64 + m.trailing_zeros() as usize;
                            m &= m - 1;
                            rank[k] = used.len() as u16;
                            used.push((min + k) as i64 + i64::from(base_vertex));
                        }
                    }
                    for i in idx.iter_mut().filter(|i| **i != 0xFFFF) {
                        *i = rank[*i as usize - min];
                    }
                    vcount = used.len() as u32;
                    gather = Some(used.into_iter().map(|v| v.max(0) as u32).collect());
                }
            }
        }
        let min_index = if gather.is_some() { 0 } else { first_min };
        if vcount == 0 {
            return Ok(());
        }

        // A miss: track the vertex memory before copying it; an admitted draw is converted into the cache.
        let mut admit = false;
        if let (Some(k), Some((again, _, seen))) = (&key, record.as_mut()) {
            let mut list = Vec::new();
            let tracked = geom::vertex_granules(k, first_vertex, vcount, gather.as_deref(), &mut list).is_some() && watch::track(&list, seen);
            if tracked {
                let bytes: usize = k.streams().iter().map(|s| vcount as usize * s.2 as usize + 16).sum();
                // (the streams of the computed fetches are allocated between this check and the copies)
                let fetched = if has_indexed { geom::STREAMS * INDEXED_STREAM_CAP } else { 0 };
                admit = *again && self.r.geom.fits(bytes + indices.as_ref().map_or(0, |i| 2 * i.len() + 4) + fetched);
            } else {
                record = None;
            }
        }
        geom::count(match (&hit, &record) {
            (Some(_), _) => geom::HIT,
            (None, Some(_)) => geom::MISS,
            (None, None) => geom::INELIGIBLE,
        });
        // Whether the draw reads its geometry from the cache's buffer rather than the ring.
        let in_cache = admit || hit.is_some();

        lap.lap(1);
        // Streams used by the attributes: upload their vertex ranges.
        let mut stream_off: FxMap<u32, (usize, u32)> = Default::default(); // stream -> (buffer offset, stride)
        if let (Some(k), Some(c)) = (&key, &hit) {
            for (s, off) in k.streams().iter().zip(c.streams) {
                stream_off.insert(s.0, (off as usize, s.2));
            }
        }
        let mut attrs = Vec::new();
        // Words of the indexed fetches (`xenos::glsl::INDEXED_WORDS_BASE`), by slot.
        let mut indexed_words: Vec<[u32; 4]> = Vec::new();
        let cached_streams = if has_indexed && self.r.geom.enabled { self.cached_indexed_streams(st, dev, src, &vattrs, elements) } else { None };
        for (i, va) in vattrs.iter().enumerate() {
            let el = element_of(va, i, elements).ok_or_else(|| format!("no declaration element for location {}", va.location))?;
            let stream = u32::from(el.stream);
            if let Some(slot) = va.indexed {
                // The shader indexes this stream with a computed register (instanced geometry): it reads the stream
                // from the storage buffer, so the whole stream from its start is copied, not the draw's vertices.
                let (base, stride, len) = self.indexed_stream(st, dev, src, stream, va.stride)?;
                let off = if let Some(cached) = &cached_streams {
                    cached.iter().find(|c| c.0 == (base, len)).ok_or("indexed stream not prepared")?.1
                } else {
                    let g = guest_bytes(base, len);
                    // SAFETY: the mapped ring; only the ranges the mirrors were given are written.
                    let ring = unsafe { std::slice::from_raw_parts_mut(self.r.ring_ptr, RING_SIZE) };
                    let mut written = 0;
                    let o = match self.r.mirrors.reuse(ring, base, g, &mut written) {
                        Some(o) => o,
                        None => {
                            let o = self.ring_alloc(len, 16)?;
                            written = len;
                            self.r.mirrors.insert(ring, o, base, g);
                            o
                        }
                    };
                    RING_BYTES[0].fetch_add(written as u64, std::sync::atomic::Ordering::Relaxed);
                    o
                };
                if !matches!(el.ty & 0x3F, 6 | 7 | 25 | 26 | 31 | 32 | 36 | 37 | 38 | 57) {
                    crate::native::warn_once(&format!("indexed vertex fetch of format {} reads zero", el.ty & 0x3F));
                }
                if indexed_words.len() <= slot as usize {
                    indexed_words.resize(slot as usize + 1, [0; 4]);
                }
                indexed_words[slot as usize] = [(off + usize::from(el.offset)) as u32, stride, len as u32 / stride, el.ty];
                continue;
            }
            let fmt = crate::res::vertex_format_ty(el.ty).ok_or_else(|| format!("vertex format {}", el.format()))?;
            if let std::collections::hash_map::Entry::Vacant(v) = stream_off.entry(stream) {
                let (base, stride, _) = self.stream_source(st, dev, src, stream, va.stride)?;
                if stride == 0 {
                    return Err(format!("stream {stream} stride 0"));
                }
                let len = vcount as usize * stride as usize;
                let off = self.data_alloc(admit, len, 16)?;
                RING_BYTES[0].fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
                if let Some(g) = &gather {
                    let st_ = stride as usize;
                    let dst = self.data_slice(admit, off, len);
                    for (k, &v) in g.iter().enumerate() {
                        swap_copy(&mut dst[k * st_..(k + 1) * st_], guest_bytes(base + v * stride, st_), 2);
                    }
                } else {
                    let from = guest_bytes(base + first_vertex * stride, len);
                    swap_copy(self.data_slice(admit, off, len), from, 2);
                }
                v.insert((off, stride));
            }
            attrs.push((va.location, stream, fmt.as_raw(), u32::from(el.offset)));
        }
        let mut bindings: Vec<(u32, u32)> = stream_off.iter().map(|(&s, &(_, stride))| (s, stride)).collect();
        bindings.sort_unstable();

        // A rectangle list gives three corners per rectangle; the fourth is built here (see `extrapolate`).
        if rect {
            let nrect = (vcount / 3) as usize;
            for &(s, stride) in &bindings {
                let stride = stride as usize;
                let (off, _) = stream_off[&s];
                let raw = self.ring_slice(off, nrect * 3 * stride).to_vec();
                let els: Vec<(vk::Format, usize)> = attrs.iter().filter(|a| a.1 == s).map(|a| (vk::Format::from_raw(a.2), a.3 as usize)).collect();
                let new_off = self.ring_alloc(nrect * 4 * stride, 16)?;
                let out = self.ring_slice(new_off, nrect * 4 * stride);
                for r in 0..nrect {
                    let v = |k: usize| &raw[(r * 3 + k) * stride..(r * 3 + k + 1) * stride];
                    let o = r * 4 * stride;
                    for k in 0..3 {
                        out[o + k * stride..o + (k + 1) * stride].copy_from_slice(v(k));
                    }
                    // Unknown attribute bytes of the fourth vertex: those of the third.
                    out[o + 3 * stride..o + 4 * stride].copy_from_slice(v(2));
                    for &(f, eo) in &els {
                        let n = crate::res::format_bytes(f);
                        if eo + n <= stride {
                            let (a, b, c) = (&v(0)[eo..eo + n], &v(1)[eo..eo + n], &v(2)[eo..eo + n]);
                            extrapolate(f, a, b, c, &mut out[o + 3 * stride + eo..o + 3 * stride + eo + n]);
                        }
                    }
                }
                stream_off.insert(s, (new_off, stride as u32));
            }
            vcount = nrect as u32 * 4;
        }
        // Index data: the draw's own indices, or a triangle list for a quad list.
        let (idx_off, idx_count, vertex_offset): (Option<usize>, u32, i32) = if let Some(c) = &hit {
            (c.indices.map(|i| i.0 as usize), c.indices.map_or(0, |i| i.1), c.vertex_offset)
        } else if let Some(idx) = &indices {
            let off = self.data_alloc(admit, idx.len() * 2, 4)?;
            let d = self.data_slice(admit, off, idx.len() * 2);
            for (d, v) in d.as_chunks_mut::<2>().0.iter_mut().zip(idx) {
                *d = v.to_le_bytes();
            }
            (Some(off), idx.len() as u32, -(min_index as i32))
        } else if rect || quad {
            // Corners 0 (top left), 1 (top right), 2 (bottom left), 3 (opposite 0) of a rectangle, or the four of a
            // quad in order: two triangles each.
            let pattern = if rect { [0, 1, 2, 1, 3, 2] } else { [0, 1, 2, 0, 2, 3] };
            let count = vcount / 4 * 6;
            let off = self.ring_alloc(count as usize * 4, 4)?;
            let d = self.ring_slice(off, count as usize * 4);
            for (o, i) in d.as_chunks_mut::<4>().0.iter_mut().zip(list_indices(vcount / 4, pattern)) {
                *o = i.to_le_bytes();
            }
            (Some(off), count, 0)
        } else {
            (None, 0, 0)
        };
        if let (Some(k), Some((_, epoch, seen))) = (key, record) {
            let data = admit.then(|| geom::Cached {
                vcount,
                first_vertex,
                vertex_offset,
                indices: idx_off.map(|o| (o as u32, idx_count)),
                streams: std::array::from_fn(|i| k.streams().get(i).and_then(|s| stream_off.get(&s.0)).map_or(0, |s| s.0 as u32)),
            });
            self.r.geom.insert(k, seen, epoch, data);
        }

        lap.lap(2);
        // Constants: both 4 KiB blocks, word-swapped.
        let vs_off = self.ring_alloc(UBO_SIZE, 256)?;
        swap_copy(self.ring_slice(vs_off, UBO_SIZE), guest_bytes(dev + layout::current().vs_constants, UBO_SIZE), 2);
        let ps_off = self.ring_alloc(UBO_SIZE, 256)?;
        swap_copy(self.ring_slice(ps_off, UBO_SIZE), guest_bytes(dev + layout::current().ps_constants, UBO_SIZE), 2);

        // Boolean and loop constants: the device's register shadows of 0x4900.. (8 words) and 0x4908.. (32 words).
        let bl_off = self.ring_alloc(BL_BLOCK_SIZE, 256)?;
        self.ring_slice(bl_off + BOOL_LOOP_SIZE, BL_BLOCK_SIZE - BOOL_LOOP_SIZE).fill(0);
        swap_copy(self.ring_slice(bl_off, BOOL_LOOP_SIZE), guest_bytes(dev + layout::current().bool_constants, BOOL_LOOP_SIZE), 2);

        if crate::native::log_frame() && std::env::var_os("WN_BL_LOG").is_some() {
            let w: Vec<String> = guest_bytes(dev + layout::current().bool_constants, BOOL_LOOP_SIZE).as_chunks::<4>().0.iter().map(|c| format!("{:x}", u32::from_be_bytes(*c))).collect();
            eprintln!("[gpu]    bool/loop constants: {}", w.join(" "));
        }

        if crate::native::log_frame() && std::env::var_os("WN_VDBG").is_some() && self.r.tiling.is_some() {
            let fc: Vec<f32> = self.ring_slice(vs_off, UBO_SIZE).as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
            eprintln!("[gpu]    vdbg vs {vs_addr:#x} c0..7 {:?} c75 {:?} c76 {:?}", &fc[0..32], &fc[300..308], &fc[304..312]);
            for &(l, s, f, o) in &attrs {
                if let Some(&(off, stride)) = stream_off.get(&s) {
                    let n = (vcount as usize).min(3);
                    let sl = self.data_slice(in_cache, off, stride as usize * n);
                    let v: Vec<String> = (0..n).map(|i| sl[i * stride as usize + o as usize..].iter().take(vk_bytes(f)).map(|b| format!("{b:02x}")).collect::<String>()).collect();
                    eprintln!("[gpu]    vdbg attr loc {l} stream {s} fmt {f} +{o} stride {stride}: {}", v.join(" "));
                }
            }
        }

        lap.lap(3);
        // Textures: prepare every sampled image (uploads and layout changes happen outside rendering).
        self.dummy()?;
        struct Bound {
            slot: u32,
            /// The image sampled.
            key: u32,
            view: vk::ImageView,
            sampler: vk::Sampler,
            /// The slot's sampling word (`xenos::glsl::TEXTURE_WORDS_BASE`).
            word: u32,
        }
        let mut bound = Vec::new();
        // The depth resolve target whose stencil a bound texture reads (see the EDRAM alias report after the draw).
        let mut stencil_src: Option<u32> = None;
        // A remembered slot skips what follows; the logs of a frame want all of it.
        let memo = self.r.tex.enabled && !crate::native::log_frame();
        for s in samplers.iter() {
            let slot = s.fetch_constant;
            let mut obj = st.texture(slot);
            let header_obj = obj;
            let slot_key = (memo && obj != 0).then(|| texcache::SlotKey {
                obj,
                header: decode::texture_header_words(obj),
                fetch: decode::fetch_constant_words(dev, slot),
                dimension: match s.dimension.as_str() {
                    "D3" => 1,
                    "Cube" => 2,
                    _ => 0,
                },
            });
            if let Some(m) = slot_key.as_ref().and_then(|k| self.r.tex.lookup(k)) {
                if m.alias.is_none_or(|(k, words)| decode::texture_header_words(k) == words) {
                    texcache::count(texcache::HIT);
                    self.tick += 1;
                    for k in m.target.into_iter().chain([m.key]) {
                        if let Some(i) = self.images.get_mut(&k) {
                            i.used = self.tick;
                        }
                    }
                    self.end_rendering_if_layout_differs(m.key, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                    self.transition(m.key, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                    stencil_src = m.target.or(stencil_src);
                    bound.push(Bound { slot, key: m.key, view: m.view, sampler: m.sampler, word: m.word });
                    continue;
                }
            }
            if slot_key.is_some() {
                texcache::count(texcache::MISS);
            }
            // A texture header may alias memory an earlier Resolve wrote through another header: sample that image.
            if obj != 0 {
                let h = decode::read_texture_header(obj);
                if let Some(&k) = self.r.resolved_base.get(&h.base) {
                    if k != obj && self.images.get(&k).is_some_and(|i| i.resolved && i.width == h.width && i.height == h.height && i.depth == 1) {
                        if crate::native::log_frame() {
                            eprintln!("[gpu]    texture {obj:#x} aliases the resolve target {k:#x} (base {:#x})", h.base);
                        }
                        obj = k;
                    }
                }
            }
            // The device's fetch constant is what the console samples: a texture object left over from an earlier
            // binding (a game reuses its header objects) may not describe it. If the fetch constant points at memory
            // a Resolve wrote, sample that image (`WN_NO_FC_ALIAS=1` disables this).
            if obj != 0 && !env_flag!("WN_NO_FC_ALIAS") && !self.images.get(&obj).is_some_and(|i| i.resolved) {
                let f = decode::read_fetch_constant(dev, slot);
                let key = f.base.wrapping_sub(0x1000) | 0xE000_0000;
                if let Some(&k) = self.r.resolved_base.get(&key) {
                    if k != obj && self.images.get(&k).is_some_and(|i| i.resolved && i.width == f.width && i.height == f.height && i.depth == 1) {
                        if crate::native::log_frame() {
                            eprintln!("[gpu]    texture {obj:#x} stale: fetch constant base {:#x} is the resolve target {k:#x}", f.base);
                        }
                        obj = k;
                    }
                }
            }
            // A shader declaring a 3D texture needs a volume view, and a 2D one a plane: a mismatch gets the fallback.
            let want_volume = s.dimension == "D3";
            let want_cube = s.dimension == "Cube";
            let dummy = |me: &mut Gpu| -> Result<Bound, String> {
                let key = if want_cube { DUMMY_CUBE } else if want_volume { DUMMY_3D } else { DUMMY };
                let view = me.sample_view(key, None, false)?;
                me.transition(key, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                Ok(Bound { slot, key, view, sampler: me.r.default_sampler, word: 0 })
            };
            if obj == 0 {
                bound.push(dummy(self)?);
                continue;
            }
            let fc = decode::read_fetch_constant(dev, slot);
            // The texture object's header may be stale (a game reuses its header objects): when it and the device's fetch
            // constant disagree and only the fetch constant has the dimension the shader samples, decode that instead
            // (`WN_NO_FC_TEX=1` disables this).
            let mut hdr_override: Option<decode::TextureFetch> = None;
            if !env_flag!("WN_NO_FC_TEX") && !self.images.get(&obj).is_some_and(|i| i.resolved) {
                let h = decode::read_texture_header(obj);
                let dim_of = |d: u32| if d == 3 { "Cube" } else if d == 2 { "D3" } else { "D2" };
                let h_base = (h.base & 0x1FFF_FFFF).wrapping_add(0x1000);
                let differs = fc.base != h_base || fc.dimension != h.dimension || (fc.width, fc.height, fc.depth, fc.format) != (h.width, h.height, h.depth, h.format);
                if fc.kind == 2 && fc.base != 0 && differs && dim_of(fc.dimension) == s.dimension.as_str() && dim_of(h.dimension) != s.dimension.as_str() {
                    let mut f = fc.clone();
                    f.base = fc.base.wrapping_sub(0x1000) | 0xE000_0000;
                    f.mip_base = if fc.mip_base != 0 { fc.mip_base.wrapping_sub(0x1000) | 0xE000_0000 } else { 0 };
                    // Synthetic image key: a hash of what describes the image.
                    let mut x: u32 = 0x811C_9DC5;
                    for v in [f.base, f.width, f.height, f.depth, f.format, f.dimension, f.pitch, f.tiled as u32, f.packed_mips as u32] {
                        x = (x ^ v).wrapping_mul(0x0100_0193);
                    }
                    crate::native::warn_once(&format!("a texture header ({}x{}x{} dim {}) does not match its fetch constant ({}x{}x{} dim {}): decoding the fetch constant", h.width, h.height, h.depth, h.dimension, f.width, f.height, f.depth, f.dimension));
                    obj = 0xFD00_0000 | (x & 0x00FF_FFFF);
                    hdr_override = Some(f);
                }
            }
            if crate::native::log_frame() && std::env::var_os("WN_TEX_LOG").is_some() {
                let h = hdr_override.clone().unwrap_or_else(|| decode::read_texture_header(obj));
                eprintln!("[tex] slot {slot} obj {obj:#x} dim {} {}x{}x{} fmt {} tiled {} pitch {} base {:#x} mipbase {:#x} packed {} fcdim {} fcsize {}x{}x{} fcbase {:#x} fcfmt {} want {}", h.dimension, h.width, h.height, h.depth, h.format, h.tiled, h.pitch, h.base, h.mip_base, h.packed_mips, fc.dimension, fc.width, fc.height, fc.depth, fc.base, fc.format, s.dimension);
            }
            // Mip levels the image holds: those of the guest data, unless it is a Resolve target (one level).
            let hdr = hdr_override.clone().unwrap_or_else(|| decode::read_texture_header(obj));
            let want = if self.images.get(&obj).is_some_and(|i| i.resolved) { 0 } else { self.mip_levels(&hdr).map_or(1, |c| c.len() as u32) };
            if let Err(e) = self.texture_image_levels(obj, &hdr, want) {
                crate::native::warn_once(&format!("texture {obj:#x}: {e}"));
                bound.push(dummy(self)?);
                continue;
            }
            // A float resolve target that is not resolved (recreated after an eviction) is read from guest memory again:
            // back to the format of a CPU-filled texture, once.
            if self.r.float_dest.contains(&obj) && !self.images[&obj].resolved {
                self.r.float_dest.remove(&obj);
                if let Err(e) = self.texture_image_levels(obj, &hdr, want) {
                    crate::native::warn_once(&format!("texture {obj:#x}: {e}"));
                    bound.push(dummy(self)?);
                    continue;
                }
            }
            let (is_volume, is_cube, resolved) = {
                let i = &self.images[&obj];
                (i.is_volume(), i.is_cube(), i.resolved)
            };
            if is_volume != want_volume || is_cube != want_cube {
                let name = |v: bool, c: bool| if c { "cube" } else if v { "3D" } else { "2D" };
                crate::native::warn_once(&format!("texture {obj:#x} is {} but the shader samples a {} (slot {slot})", name(is_volume, is_cube), name(want_volume, want_cube)));
                bound.push(dummy(self)?);
                continue;
            }
            // An 8_8_8_8 header over the memory of a depth resolve: its blue is the stencil byte, held apart (no exponent bias).
            if obj != header_obj && header_obj != 0 && decode::read_texture_header(header_obj).format == 6 {
                if let Some(&(a, true)) = self.r.depth_resolved.get(&obj) {
                    if self.images.contains_key(&a) {
                        self.end_rendering_if_layout_differs(a, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                        self.transition(a, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                        let view = self.sample_view(a, Some([4, 4, 0, 5]), false)?;
                        let sampler = self.sampler(&fc, 1)?;
                        self.images.get_mut(&a).unwrap().used = self.tick;
                        if crate::native::log_frame() {
                            eprintln!("[gpu]    texture {header_obj:#x} reads the stencil of the depth resolve {obj:#x}");
                        }
                        stencil_src = Some(obj);
                        if let Some(k) = slot_key {
                            let alias = (obj != header_obj).then(|| (obj, decode::texture_header_words(obj)));
                            let generation = self.r.tex.generation;
                            self.r.tex.remember(k, texcache::SlotMemo { generation, key: a, view, sampler, word: 0, target: Some(obj), serial: None, alias });
                        }
                        bound.push(Bound { slot, key: a, view, sampler, word: 0 });
                        continue;
                    }
                }
            }
            if crate::native::log_frame() {
                eprintln!("[gpu]    bind slot {slot} obj {obj:#x} resolved {resolved} base {:#x} | device fc base {:#x} {}x{} fmt {} -> resolved by base {:?}", decode::read_texture_header(obj).base, fc.base, fc.width, fc.height, fc.format, self.r.resolved_base.get(&decode::read_texture_header(obj).base));
            }
            if !resolved {
                if let Err(e) = self.upload_cpu_texture(obj, &hdr) {
                    crate::native::warn_once(&e);
                }
            }
            self.end_rendering_if_layout_differs(obj, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            self.transition(obj, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            let use_swz = !self.images[&obj].resolved;
            let (snorm, word) = self.sampling_word(obj, &fc, use_swz);
            let view = self.sample_view(obj, use_swz.then_some(fc.swizzle), snorm)?;
            let levels = if self.images[&obj].resolved { 1 } else { self.images[&obj].levels };
            let sampler = self.sampler(&fc, levels)?;
            if let Some(k) = slot_key {
                // A CPU-filled texture is remembered only while its memory is tracked.
                let serial = if self.images[&obj].resolved { Some(None) } else { self.r.tex.cpu.get_mut(&obj).and_then(|c| c.clean().then_some(Some(c.serial))) };
                if let Some(serial) = serial {
                    // (a header made up from the fetch constant has no object to read)
                    let alias = (obj != header_obj && hdr_override.is_none()).then(|| (obj, decode::texture_header_words(obj)));
                    let generation = self.r.tex.generation;
                    self.r.tex.remember(k, texcache::SlotMemo { generation, key: obj, view, sampler, word, target: None, serial, alias });
                }
            }
            bound.push(Bound { slot, key: obj, view, sampler, word });
        }
        for b in &bound {
            self.ring_slice(bl_off + BOOL_LOOP_SIZE + 4 * b.slot as usize, 4).copy_from_slice(&b.word.to_le_bytes());
        }
        // Indexed vertex fetches: one `uvec4` per slot, then the guest index of the draw's vertex 0 (`r0.x`).
        if has_indexed {
            let n = vattrs.iter().filter_map(|a| a.indexed).max().map_or(0, |m| m as usize + 1);
            let base = bl_off + BOOL_LOOP_SIZE + 80;
            for (k, w) in indexed_words.iter().enumerate() {
                for (j, x) in w.iter().enumerate() {
                    self.ring_slice(base + 16 * k + 4 * j, 4).copy_from_slice(&x.to_le_bytes());
                }
            }
            let bias = if rect || matches!(src, Source::UserData { .. }) { 0 } else { first_vertex };
            self.ring_slice(base + 16 * n, 4).copy_from_slice(&bias.to_le_bytes());
        }

        if let Some(sig) = &pass {
            self.pass_describe(sig, &bound.iter().map(|b| (b.slot, b.key, decode::read_fetch_constant(dev, b.slot).exp_adjust)).collect::<Vec<_>>());
        }

        lap.lap(4);
        // Target and state.
        let (mut ckey, mut dkey) = self.target_keys(st)?;
        let (fx, fy) = self.redirect_to_alias(st, &mut ckey, &mut dkey);
        let depth_fmt = dkey.map(|d| self.images[&d].format);
        let sh = Shadows::read(dev);
        let key = PipeKey {
            vs: vs_addr,
            ps: ps_addr,
            attrs: if self.r.vid.is_some() { Vec::new() } else { attrs.clone() },
            bindings: if self.r.vid.is_some() { Vec::new() } else { bindings.clone() },
            topology: topology.as_raw(),
            blend: if sh.blend_enabled() { sh.blend_control0 } else { 0 },
            colours: std::array::from_fn(|i| ckey.keys().get(i).map_or((0, 0), |k| (self.images[k].format.as_raw(), sh.color_mask() >> (4 * i) & 0xF))),
            ncolours: ckey.n,
            depth: dkey.map(|_| (sh.z_enable(), sh.z_write(), sh.z_func())),
            stencil: dkey.and(sh.stencil()),
            cull: sh.cull(),
            depth_bias: dkey.is_some() && sh.z_enable() && sh.depth_bias().is_some(),
            samples: self.images[if ckey.n > 0 { &ckey.k[0] } else { dkey.as_ref().ok_or("no attachments")? }].samples,
        };
        let pipe = self.pipeline(&key, depth_fmt)?;
        lap.lap(5);
        self.begin_target(ckey, dkey)?;
        lap.lap(6);
        let target = self.r.active.unwrap().area;
        // In the pixels of the surface the guest bound.
        let area = (target.0 / fx, target.1 / fy);

        // Descriptor set.
        let layouts = [self.r.set_layout];
        // SAFETY: valid pool and layout.
        let set = unsafe { self.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.r.pool).set_layouts(&layouts)) }
            .map_err(|e| format!("descriptor set: {e:?}"))?[0];
        // The buffer the indexed fetches' offsets point into.
        let (fetched, fetched_len) = if cached_streams.is_some() { (self.r.geom.buffer, geom::SIZE) } else { (self.r.ring, RING_SIZE) };
        let bi = [
            vk::DescriptorBufferInfo { buffer: self.r.ring, offset: 0, range: UBO_SIZE as u64 },
            vk::DescriptorBufferInfo { buffer: self.r.ring, offset: 0, range: UBO_SIZE as u64 },
            vk::DescriptorBufferInfo { buffer: self.r.ring, offset: 0, range: BL_BLOCK_SIZE as u64 },
            vk::DescriptorBufferInfo { buffer: fetched, offset: 0, range: fetched_len as u64 },
        ];
        let ii: Vec<[vk::DescriptorImageInfo; 1]> = bound
            .iter()
            .map(|b| [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: b.view, image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL }])
            .collect();
        let si: Vec<[vk::DescriptorImageInfo; 1]> = bound.iter().map(|b| [vk::DescriptorImageInfo { sampler: b.sampler, image_view: vk::ImageView::null(), image_layout: vk::ImageLayout::UNDEFINED }]).collect();
        let mut w = vec![
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC).buffer_info(&bi[0..1]),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC).buffer_info(&bi[1..2]),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC).buffer_info(&bi[2..3]),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(xenos::glsl::VERTEX_DATA_BINDING).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&bi[3..4]),
        ];
        for (k, b) in bound.iter().enumerate() {
            w.push(vk::WriteDescriptorSet::default().dst_set(set).dst_binding(16 + b.slot).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&ii[k]));
            w.push(vk::WriteDescriptorSet::default().dst_set(set).dst_binding(32 + b.slot).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&si[k]));
        }
        // SAFETY: the infos outlive the call.
        unsafe { self.device.update_descriptor_sets(&w, &[]) };

        lap.lap(7);
        // Viewport (the translated shaders already negate Y, so D3D's up stays up) and scissor.
        let (vx, vy, vw, vh, z0, z1, sc) = if let Some(tl) = self.r.tiling {
            let r = tl.rect;
            let (z0, z1) = sh.depth_range();
            (r.0 as f32, r.1 as f32, (r.2 - r.0) as f32, (r.3 - r.1) as f32, z0, z1, r)
        } else {
            let (x, y, w, h) = sh.viewport_rect();
            let (z0, z1) = sh.depth_range();
            let (l, tp, r, b) = sh.scissor();
            let ok = w >= 1.0 && h >= 1.0;
            if ok {
                (x, y, w, h, z0, z1, (l, tp, r, b))
            } else {
                (0.0, 0.0, area.0 as f32, area.1 as f32, 0.0, 1.0, (0, 0, area.0, area.1))
            }
        };
        // Viewport transform off (`PA_CL_VTE_CNTL`): the shader's positions are pixels with z already in depth range, so
        // it maps them back to clip space for a viewport over the whole area (or the tiles).
        let (vx, vy, vw, vh, z0, z1) = if sh.screen_space() {
            let (vx, vy, vw, vh) = if self.r.tiling.is_some() { (vx, vy, vw, vh) } else { (0.0, 0.0, area.0 as f32, area.1 as f32) };
            let screen = [2.0 / vw - 1.0, -2.0 / vh - 1.0, -1.0 - 2.0 * vx / vw, 1.0 + 2.0 * vy / vh];
            for (k, v) in screen.iter().enumerate() {
                self.ring_slice(bl_off + BOOL_LOOP_SIZE + 64 + 4 * k, 4).copy_from_slice(&v.to_le_bytes());
            }
            (vx, vy, vw, vh, 0.0, 1.0)
        } else {
            (vx, vy, vw, vh, z0, z1)
        };
        let sc = {
            let (l, tp, r, b) = (sc.0.min(area.0), sc.1.min(area.1), sc.2.min(area.0), sc.3.min(area.1));
            if r > l && b > tp { (l, tp, r, b) } else { (0, 0, area.0, area.1) }
        };
        // D3D's pixel centre is at the integer corner (`PA_SU_VTX_CNTL.PIX_CENTER` = D3D zero: Xenia adds half a pixel
        // to vertices then); the animation pre-compensates its quads by -0.5 px, so the hardware's +0.5 px is applied.
        let half = if env_flag!("WN_NO_HALF_PIXEL") { 0.0 } else { 0.5 };
        let (sx, sy) = (fx as f32, fy as f32);
        let sc = (sc.0 * fx, sc.1 * fy, sc.2 * fx, sc.3 * fy);
        let viewport = vk::Viewport { x: (vx + half) * sx, y: (vy + half) * sy, width: vw * sx, height: vh * sy, min_depth: z0.clamp(0.0, 1.0), max_depth: z1.clamp(0.0, 1.0) };
        let scissor = vk::Rect2D { offset: vk::Offset2D { x: sc.0 as i32, y: sc.1 as i32 }, extent: vk::Extent2D { width: sc.2 - sc.0, height: sc.3 - sc.1 } };
        lap.lap(8);
        // SAFETY: recording inside the rendering instance, everything bound is alive until the fence.
        unsafe {
            let d = &self.device;
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, pipe);
            if let Some(vid) = &self.r.vid {
                let b2: Vec<_> = bindings.iter().map(|&(b, stride)| vk::VertexInputBindingDescription2EXT::default().binding(b).stride(stride).input_rate(vk::VertexInputRate::VERTEX).divisor(1)).collect();
                let a2: Vec<_> = attrs.iter().map(|&(l, b, f, o)| vk::VertexInputAttributeDescription2EXT::default().location(l).binding(b).format(vk::Format::from_raw(f)).offset(o)).collect();
                vid.cmd_set_vertex_input(self.cmd, &b2, &a2);
            }
            d.cmd_set_viewport(self.cmd, 0, &[viewport]);
            d.cmd_set_scissor(self.cmd, 0, &[scissor]);
            if let (true, Some((constant, slope))) = (key.depth_bias, sh.depth_bias()) {
                // The slope is per guest pixel; a surface drawn with more host pixels has flatter slopes per pixel.
                let slope = slope * fx.max(fy) as f32;
                if let Some(ext) = &self.r.float_bias {
                    let mut rep = vk::DepthBiasRepresentationInfoEXT::default().depth_bias_representation(vk::DepthBiasRepresentationEXT::FLOAT);
                    let info = vk::DepthBiasInfoEXT::default().depth_bias_constant_factor(constant).depth_bias_slope_factor(slope).push_next(&mut rep);
                    (ext.fp().cmd_set_depth_bias2_ext)(self.cmd, &info);
                } else {
                    // One core unit of a float depth buffer is 2^-24 for depths in [0.5, 1).
                    d.cmd_set_depth_bias(self.cmd, constant * (1 << 24) as f32, 0.0, slope);
                }
            }
            if key.stencil.is_some() {
                for (face, (r, m, w)) in [vk::StencilFaceFlags::FRONT, vk::StencilFaceFlags::BACK].into_iter().zip(sh.stencil_masks()) {
                    d.cmd_set_stencil_reference(self.cmd, face, r);
                    d.cmd_set_stencil_compare_mask(self.cmd, face, m);
                    d.cmd_set_stencil_write_mask(self.cmd, face, w);
                }
            }
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.r.pipe_layout, 0, &[set], &[vs_off as u32, ps_off as u32, bl_off as u32]);
            let geometry = if in_cache { self.r.geom.buffer } else { self.r.ring };
            for &(s, _) in &bindings {
                d.cmd_bind_vertex_buffers(self.cmd, s, &[geometry], &[stream_off[&s].0 as u64]);
            }
            self.r.chunk_draws += 1;
            if let Some(p) = self.r.prof.as_mut() {
                p.draws += 1;
            }
            if let Some(io) = idx_off {
                // The guest's indices are 16-bit; the lists built here are not, a draw can exceed 65536 vertices.
                let ty = if indices.is_some() || hit.is_some() { vk::IndexType::UINT16 } else { vk::IndexType::UINT32 };
                d.cmd_bind_index_buffer(self.cmd, geometry, io as u64, ty);
                d.cmd_draw_indexed(self.cmd, idx_count, 1, 0, vertex_offset, 0);
            } else {
                d.cmd_draw(self.cmd, vcount, 1, 0, 0);
            }
        }
        lap.lap(9);
        if self.r.prof.as_ref().is_some_and(|p| p.per_draw) {
            let a = self.r.prof.as_ref().unwrap().last;
            let b = self.prof_stamp();
            let idx = |ad: u32| self.shaders.get(&ad).map_or(0, |s| s.index);
            let l = format!("vs{} ps{} area {}x{} verts {} z{:?} blend {:#x} sc {}x{}", idx(vs_addr), idx(ps_addr), area.0, area.1, vcount.min(100), key.depth, key.blend, sc.2 - sc.0, sc.3 - sc.1);
            self.r.prof.as_mut().unwrap().dspans.push((a, b, l));
        }
        if let Some(src) = stencil_src {
            let rgba8 = ckey.n == 1 && self.images[&ckey.k[0]].format == vk::Format::R8G8B8A8_UNORM;
            let state = AliasState { colours: ckey.n, rgba8, color_info: sh.color_info, depth_info: sh.depth_info, depth: dkey.is_some() && self.r.tiling.is_none(), z_test: sh.z_enable(), z_write: sh.z_write(), stencil: sh.stencil().is_some(), mask: sh.color_mask() };
            if let (Some(from_depth), Some(d)) = (edram_alias(&state), dkey) {
                if let Err(e) = self.report_edram_alias(ckey.k[0], d, src, from_depth) {
                    crate::native::warn_once(&e);
                }
            }
        }
        Ok(())
    }

    fn end_rendering_if_layout_differs(&mut self, key: u32, to: vk::ImageLayout) {
        if self.images.get(&key).is_some_and(|i| i.layout != to) {
            self.end_rendering();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quad_lists_go_past_65536_vertices() {
        assert_eq!(list_indices(20_000, [0, 1, 2, 0, 2, 3]).last(), Some(79_999));
    }

    #[test]
    fn resolve_exponent_bias() {
        assert_eq!(resolve_exponent(0xEC00_0000), -5);
        assert_eq!(resolve_exponent(0x2C00_0000), 11);
        assert_eq!(resolve_exponent(0x0000_0302), 0);
    }

    #[test]
    fn edram_alias_detection() {
        let ok = AliasState { colours: 1, rgba8: true, color_info: 0x750, depth_info: 0x10750, depth: true, z_test: false, z_write: false, stencil: false, mask: 1 };
        assert_eq!(edram_alias(&ok), Some(false));
        assert_eq!(edram_alias(&AliasState { mask: 0xF, color_info: 0x540, depth_info: 0x10540, ..ok }), Some(true));
        assert_eq!(edram_alias(&AliasState { mask: 0x7, ..ok }), None);
        assert_eq!(edram_alias(&AliasState { depth_info: 0x10540, ..ok }), None);
        assert_eq!(edram_alias(&AliasState { z_write: true, ..ok }), None);
        assert_eq!(edram_alias(&AliasState { stencil: true, ..ok }), None);
        assert_eq!(edram_alias(&AliasState { rgba8: false, ..ok }), None);
        assert_eq!(edram_alias(&AliasState { depth: false, ..ok }), None);
    }

    #[test]
    fn edram_half_tile_strips() {
        assert_eq!(edram_half_tiles(160), [(0, 40, 40), (40, 0, 40), (80, 120, 40), (120, 80, 40)]);
        assert_eq!(edram_half_tiles(1280).len(), 32);
    }

    #[test]
    fn endian_swaps() {
        let src = [1u8, 2, 3, 4];
        let mut d = [0u8; 4];
        swap_copy(&mut d, &src, 2);
        assert_eq!(d, [4, 3, 2, 1]);
        swap_copy(&mut d, &src, 1);
        assert_eq!(d, [2, 1, 4, 3]);
        swap_copy(&mut d, &src, 3);
        assert_eq!(d, [3, 4, 1, 2]);
        swap_copy(&mut d, &src, 0);
        assert_eq!(d, src);
    }

    #[test]
    fn hash_changes_with_content() {
        let a = vec![0u8; 37];
        let mut b = a.clone();
        b[36] = 1;
        assert_ne!(hash_bytes(&a), hash_bytes(&b));
        assert_eq!(hash_bytes(&a), hash_bytes(&a.clone()));
    }

    #[test]
    fn rect_list_fourth_corner() {
        let le = |v: [f32; 3]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let mut out = [0u8; 12];
        extrapolate(vk::Format::R32G32B32_SFLOAT, &le([-1.0, 1.0, 0.0]), &le([1.0, 1.0, 0.0]), &le([-1.0, -1.0, 0.0]), &mut out);
        assert_eq!(out.to_vec(), le([1.0, -1.0, 0.0]));
        let h = |v: [f32; 2]| v.iter().flat_map(|x| f32_to_half(*x).to_le_bytes()).collect::<Vec<u8>>();
        let mut o2 = [0u8; 4];
        extrapolate(vk::Format::R16G16_SFLOAT, &h([0.0, 1.0]), &h([1.0, 1.0]), &h([0.0, 0.0]), &mut o2);
        assert_eq!(o2.to_vec(), h([1.0, 0.0]));
        assert_eq!(half_to_f32(f32_to_half(0.0625)), 0.0625);
        assert_eq!(half_to_f32(f32_to_half(-3.5)), -3.5);
        let mut o3 = [0u8; 4];
        extrapolate(vk::Format::R8G8B8A8_UNORM, &[0, 0, 0, 255], &[255, 0, 0, 255], &[0, 255, 0, 255], &mut o3);
        assert_eq!(o3, [255, 255, 0, 255]);
    }

    #[test]
    fn blend_codes() {
        assert_eq!(blend_factor(6), vk::BlendFactor::SRC_ALPHA);
        assert_eq!(blend_factor(7), vk::BlendFactor::ONE_MINUS_SRC_ALPHA);
        assert_eq!(blend_op(4), vk::BlendOp::REVERSE_SUBTRACT);
    }
}

/// The fourth corner of a Xenos rectangle list from the first three: `b + c - a` per component (the
/// rectangle's corners are `a`, `b` and `c` with `a` the one shared by both edges). Formats that cannot be
/// interpolated linearly keep `c`'s bytes (the caller pre-fills them).
fn extrapolate(f: vk::Format, a: &[u8], b: &[u8], c: &[u8], out: &mut [u8]) {
    use vk::Format as F;
    let f32s = |x: &[u8]| -> Vec<f32> { x.chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect() };
    match f {
        F::R32_SFLOAT | F::R32G32_SFLOAT | F::R32G32B32_SFLOAT | F::R32G32B32A32_SFLOAT => {
            let (a, b, c) = (f32s(a), f32s(b), f32s(c));
            for (i, o) in out.chunks_mut(4).enumerate() {
                o.copy_from_slice(&(b[i] + c[i] - a[i]).to_le_bytes());
            }
        }
        F::R16G16_SFLOAT | F::R16G16B16A16_SFLOAT => {
            let h = |x: &[u8]| -> Vec<f32> { x.chunks(2).map(|c| half_to_f32(u16::from_le_bytes([c[0], c[1]]))).collect() };
            let (a, b, c) = (h(a), h(b), h(c));
            for (i, o) in out.chunks_mut(2).enumerate() {
                o.copy_from_slice(&f32_to_half(b[i] + c[i] - a[i]).to_le_bytes());
            }
        }
        F::R16G16_SNORM | F::R16G16B16A16_SNORM | F::R16G16_SSCALED | F::R16G16B16A16_SSCALED => {
            for (i, o) in out.chunks_mut(2).enumerate() {
                let g = |x: &[u8]| i32::from(i16::from_le_bytes([x[2 * i], x[2 * i + 1]]));
                o.copy_from_slice(&((g(b) + g(c) - g(a)).clamp(-32767, 32767) as i16).to_le_bytes());
            }
        }
        F::R8G8B8A8_UNORM | F::R8G8B8A8_USCALED => {
            for (i, o) in out.iter_mut().enumerate() {
                *o = (i32::from(b[i]) + i32::from(c[i]) - i32::from(a[i])).clamp(0, 255) as u8;
            }
        }
        _ => {}
    }
}

fn half_to_f32(h: u16) -> f32 {
    let (s, e, m) = ((h >> 15) & 1, (h >> 10) & 0x1F, h & 0x3FF);
    let v = match e {
        0 => f32::from(m) * 2f32.powi(-24),
        31 => if m == 0 { f32::INFINITY } else { f32::NAN },
        _ => (1.0 + f32::from(m) / 1024.0) * 2f32.powi(i32::from(e) - 15),
    };
    if s == 1 { -v } else { v }
}

fn f32_to_half(v: f32) -> u16 {
    let s = if v.is_sign_negative() { 0x8000u16 } else { 0 };
    let a = v.abs();
    if a.is_nan() {
        return 0x7E00;
    }
    if a >= 65520.0 {
        return s | 0x7C00;
    }
    if a < 2f32.powi(-14) {
        return s | (a * 2f32.powi(24)).round() as u16;
    }
    let e = a.log2().floor() as i32;
    let m = ((a / 2f32.powi(e) - 1.0) * 1024.0).round() as u32;
    s | (((e + 15) as u32) << 10).wrapping_add(m) as u16
}

/// Source rectangle of a Resolve (or the destination's extent) clipped to both images: left, top, width, height.
fn clip_rect(rect: Option<Rect>, (sw, sh): (u32, u32), (dw, dh): (u32, u32), (dx, dy): (u32, u32)) -> (u32, u32, u32, u32) {
    let (dw, dh) = (dw.saturating_sub(dx), dh.saturating_sub(dy));
    let (l, tp, w, h) = match rect {
        Some((l, tp, r, b)) => (l.max(0) as u32, tp.max(0) as u32, (r - l).max(0) as u32, (b - tp).max(0) as u32),
        None => (0, 0, dw, dh),
    };
    (l, tp, w.min(sw.saturating_sub(l)).min(dw), h.min(sh.saturating_sub(tp)).min(dh))
}

#[cfg(test)]
mod clip_tests {
    use super::*;

    #[test]
    fn clipping() {
        assert_eq!(clip_rect(None, (640, 352), (320, 176), (0, 0)), (0, 0, 320, 176));
        assert_eq!(clip_rect(Some((600, 300, 700, 400)), (640, 352), (320, 176), (0, 0)), (600, 300, 40, 52));
        assert_eq!(clip_rect(Some((-5, 0, 10, 10)), (640, 352), (320, 176), (0, 0)), (0, 0, 15, 10));
        assert_eq!(clip_rect(Some((700, 0, 800, 10)), (640, 352), (640, 352), (0, 0)).2, 0);
        assert_eq!(clip_rect(Some((864, 0, 1280, 704)), (1280, 720), (1280, 704), (864, 0)), (864, 0, 416, 704));
        assert_eq!(clip_rect(None, (640, 352), (320, 176), (300, 0)), (0, 0, 20, 176));
    }
}

/// Mid-frame ring flushes since the last call: (count, seconds spent waiting for the fence).
static FLUSH_STATS: std::sync::Mutex<(u32, f64)> = std::sync::Mutex::new((0, 0.0));

/// Render-pass ends (with their barrier), layout transitions, render-pass opens, pipelines built since the last report.
static COUNTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Per-stage nanoseconds of `Gpu::draw` since the last report (`WN_FPS_LOG`).
static STAGES: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];
pub(crate) const STAGE_NAMES: [&str; 11] = ["setup", "indices", "vertices", "consts", "textures", "pipeline", "target", "descset", "state", "record", "sync-cpu"];

/// Stage clock: `lap(i)` charges the time since the previous lap to stage `i`; free when `WN_FPS_LOG` is unset.
pub(crate) struct Lap(Option<u64>);

/// CPU time of the calling thread in ns (preemption and lock waits are not counted).
pub(crate) fn thread_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

impl Lap {
    pub(crate) fn new() -> Lap {
        Lap(crate::native::fps_enabled().then(thread_ns))
    }
    pub(crate) fn lap(&mut self, i: usize) {
        if let Some(t) = &mut self.0 {
            let n = thread_ns();
            STAGES[i].fetch_add(n - *t, std::sync::atomic::Ordering::Relaxed);
            *t = n;
        }
    }
}

pub(crate) fn take_stages() -> [u64; 11] {
    std::array::from_fn(|i| STAGES[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

fn count(i: usize) {
    COUNTS[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn take_counts() -> [u64; 4] {
    std::array::from_fn(|i| COUNTS[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

pub(crate) fn take_flush_stats() -> (u32, f64, u64, u64) {
    let (n, t) = std::mem::take(&mut *FLUSH_STATS.lock().unwrap());
    let take = |i: usize| RING_BYTES[i].swap(0, std::sync::atomic::Ordering::Relaxed);
    (n, t, take(0), take(1))
}

/// Ring bytes since the last report: vertex streams, CPU texture uploads.
static RING_BYTES: [std::sync::atomic::AtomicU64; 2] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

fn vk_bytes(f: i32) -> usize {
    crate::res::format_bytes(vk::Format::from_raw(f))
}
