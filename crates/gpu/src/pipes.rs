//! Graphics pipelines: their key, their construction, and everything that keeps a compilation off the render
//! thread. A `VkPipelineCache` and the list of the keys seen are stored next to the translated shaders
//! (`<shader dir>/pipelines/`), and background threads rebuild the listed pipelines at start.
//!
//! `WN_NO_PIPE_CACHE=1` turns all of it off (pipelines are built on the render thread, nothing is kept).

use crate::geom::FxMap;
use ash::vk;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Everything a pipeline is built from. Shaders are named by their content (`shaders::Shader::id`), so that a key
/// means the same thing in another run.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) struct PipeKey {
    pub vs: u64,
    /// 0: no pixel shader.
    pub ps: u64,
    pub attrs: Vec<(u32, u32, i32, u32)>,
    pub bindings: Vec<(u32, u32)>,
    pub topology: i32,
    pub blend: u32,
    /// (format, write mask of `RB_COLOR_MASK`) of the first `ncolours` attachments.
    pub colours: [(i32, u32); 4],
    pub ncolours: usize,
    /// Format of the depth and stencil attachment (`VK_FORMAT_UNDEFINED`: none).
    pub depth_fmt: i32,
    pub depth: Option<(bool, bool, u32)>,
    /// Stencil functions and ops of both faces (`Shadows::stencil`); references and masks are dynamic.
    pub stencil: Option<[(u32, u32, u32, u32); 2]>,
    pub cull: (bool, bool, bool),
    /// Polygon offset on (`Shadows::depth_bias`); the values are dynamic.
    pub depth_bias: bool,
    pub samples: u32,
}

pub(crate) fn blend_factor(code: u32) -> vk::BlendFactor {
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

pub(crate) fn blend_op(code: u32) -> vk::BlendOp {
    match code {
        1 => vk::BlendOp::SUBTRACT,
        2 => vk::BlendOp::MIN,
        3 => vk::BlendOp::MAX,
        4 => vk::BlendOp::REVERSE_SUBTRACT,
        _ => vk::BlendOp::ADD,
    }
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

/// Builds the pipeline of `key`; callable from any thread. With `dynamic_vi` the vertex layout is set per draw.
fn build(device: &ash::Device, layout: vk::PipelineLayout, cache: vk::PipelineCache, vs: vk::ShaderModule, ps: Option<vk::ShaderModule>, key: &PipeKey, dynamic_vi: bool) -> Result<vk::Pipeline, String> {
    let mut stages = vec![vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main")];
    if let Some(ps) = ps {
        stages.push(vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(ps).name(c"main"));
    }
    let binds: Vec<_> = key.bindings.iter().map(|&(b, s)| vk::VertexInputBindingDescription { binding: b, stride: s, input_rate: vk::VertexInputRate::VERTEX }).collect();
    let attrs: Vec<_> = key.attrs.iter().map(|&(l, b, f, o)| vk::VertexInputAttributeDescription { location: l, binding: b, format: vk::Format::from_raw(f), offset: o }).collect();
    let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&binds).vertex_attribute_descriptions(&attrs);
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
    if key.depth_fmt != 0 {
        let d = vk::Format::from_raw(key.depth_fmt);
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
        .layout(layout)
        .push_next(&mut ri);
    // SAFETY: all referenced structures live through the call.
    Ok(unsafe { device.create_graphics_pipelines(cache, &[ci], None) }.map_err(|(_, e)| format!("pipeline: {e:?}"))?[0])
}

// ---- the key list on disk ----

const LIST_MAGIC: &[u8; 4] = b"WNPL";
/// Version of the record format below.
const LIST_VERSION: u32 = 1;
/// Longest record believed.
const MAX_RECORD: usize = 4096;

fn list_header(rt_version: u32, dynamic_vi: bool) -> Vec<u8> {
    let mut h = LIST_MAGIC.to_vec();
    h.extend(LIST_VERSION.to_le_bytes());
    h.extend(rt_version.to_le_bytes());
    h.push(u8::from(dynamic_vi));
    h
}

fn put(out: &mut Vec<u8>, words: &[u32]) {
    words.iter().for_each(|w| out.extend(w.to_le_bytes()));
}

/// One record: its length, then the fields of the key.
fn encode_record(k: &PipeKey) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend(k.vs.to_le_bytes());
    p.extend(k.ps.to_le_bytes());
    put(&mut p, &[k.attrs.len() as u32]);
    k.attrs.iter().for_each(|&(a, b, c, d)| put(&mut p, &[a, b, c as u32, d]));
    put(&mut p, &[k.bindings.len() as u32]);
    k.bindings.iter().for_each(|&(a, b)| put(&mut p, &[a, b]));
    put(&mut p, &[k.topology as u32, k.blend]);
    k.colours.iter().for_each(|&(f, m)| put(&mut p, &[f as u32, m]));
    put(&mut p, &[k.ncolours as u32, k.depth_fmt as u32]);
    let (t, w, f) = k.depth.unwrap_or_default();
    put(&mut p, &[u32::from(k.depth.is_some()), u32::from(t), u32::from(w), f]);
    put(&mut p, &[u32::from(k.stencil.is_some())]);
    k.stencil.unwrap_or_default().iter().for_each(|&(a, b, c, d)| put(&mut p, &[a, b, c, d]));
    put(&mut p, &[u32::from(k.cull.0), u32::from(k.cull.1), u32::from(k.cull.2), u32::from(k.depth_bias), k.samples]);
    let mut out = (p.len() as u32).to_le_bytes().to_vec();
    out.extend(p);
    out
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u32(&mut self) -> Option<u32> {
        let (a, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_le_bytes(*a))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from(self.u32()?) | u64::from(self.u32()?) << 32)
    }
    fn words<const N: usize>(&mut self) -> Option<[u32; N]> {
        let mut w = [0; N];
        for x in &mut w {
            *x = self.u32()?;
        }
        Some(w)
    }
    fn count(&mut self) -> Option<u32> {
        self.u32().filter(|&n| n <= 64)
    }
}

fn decode_key(payload: &[u8]) -> Option<PipeKey> {
    let mut r = Reader(payload);
    let (vs, ps) = (r.u64()?, r.u64()?);
    let attrs = (0..r.count()?).map(|_| r.words::<4>().map(|[a, b, c, d]| (a, b, c as i32, d))).collect::<Option<Vec<_>>>()?;
    let bindings = (0..r.count()?).map(|_| r.words::<2>().map(|[a, b]| (a, b))).collect::<Option<Vec<_>>>()?;
    let [topology, blend] = r.words()?;
    let mut colours = [(0, 0); 4];
    for c in &mut colours {
        let [f, m] = r.words()?;
        *c = (f as i32, m);
    }
    let [ncolours, depth_fmt] = r.words()?;
    let [has_depth, t, w, f] = r.words()?;
    let [has_stencil] = r.words()?;
    let mut faces = [(0, 0, 0, 0); 2];
    for s in &mut faces {
        let [a, b, c, d] = r.words()?;
        *s = (a, b, c, d);
    }
    let [cf, cb, ccw, bias, samples] = r.words()?;
    (ncolours <= 4 && r.0.is_empty()).then_some(PipeKey {
        vs,
        ps,
        attrs,
        bindings,
        topology: topology as i32,
        blend,
        colours,
        ncolours: ncolours as usize,
        depth_fmt: depth_fmt as i32,
        depth: (has_depth != 0).then_some((t != 0, w != 0, f)),
        stencil: (has_stencil != 0).then_some(faces),
        cull: (cf != 0, cb != 0, ccw != 0),
        depth_bias: bias != 0,
        samples,
    })
}

/// The keys of a list file, without duplicates and in the order written, and how many bytes of it are valid
/// (0: another format or version, start over). A truncated or damaged record ends the list.
fn decode_list(data: &[u8], rt_version: u32, dynamic_vi: bool) -> (Vec<PipeKey>, usize) {
    let header = list_header(rt_version, dynamic_vi);
    if !data.starts_with(&header) {
        return (Vec::new(), 0);
    }
    let (mut keys, mut seen, mut at) = (Vec::new(), HashSet::new(), header.len());
    while let Some((len, rest)) = data[at..].split_first_chunk::<4>() {
        let len = u32::from_le_bytes(*len) as usize;
        let Some(key) = rest.get(..len).filter(|_| len <= MAX_RECORD).and_then(decode_key) else { break };
        at += 4 + len;
        if seen.insert(key.clone()) {
            keys.push(key);
        }
    }
    (keys, at)
}

/// Opens the list for appending, keeping its valid part only.
fn open_list(path: &Path, rt_version: u32, dynamic_vi: bool) -> std::io::Result<(Vec<PipeKey>, std::fs::File)> {
    let data = std::fs::read(path).unwrap_or_default();
    let (keys, valid) = decode_list(&data, rt_version, dynamic_vi);
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    if valid < data.len() {
        file.set_len(valid as u64)?;
    }
    if valid == 0 {
        file.write_all(&list_header(rt_version, dynamic_vi))?;
    }
    Ok((keys, file))
}

// ---- the VkPipelineCache on disk ----

const CACHE_MAGIC: &[u8; 4] = b"WNPC";

/// What the header of a `VkPipelineCache` blob must match to be handed to this driver.
#[derive(Clone, Copy)]
pub(crate) struct DeviceIdentity {
    pub vendor: u32,
    pub device: u32,
    pub uuid: [u8; 16],
}

/// The file: magic, length and hash of the blob (a damaged one never reaches the driver), then the blob.
fn wrap_cache(blob: &[u8]) -> Vec<u8> {
    let mut out = CACHE_MAGIC.to_vec();
    out.extend((blob.len() as u64).to_le_bytes());
    out.extend(hash(blob).to_le_bytes());
    out.extend_from_slice(blob);
    out
}

fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The blob of a cache file, when it is whole and was written by this device and driver.
fn unwrap_cache<'a>(file: &'a [u8], id: &DeviceIdentity) -> Option<&'a [u8]> {
    let rest = file.strip_prefix(CACHE_MAGIC)?;
    let (len, rest) = rest.split_first_chunk::<8>()?;
    let (sum, blob) = rest.split_first_chunk::<8>()?;
    if u64::from_le_bytes(*len) != blob.len() as u64 || u64::from_le_bytes(*sum) != hash(blob) {
        return None;
    }
    // VkPipelineCacheHeaderVersionOne: size, version, vendor, device, UUID.
    let mut r = Reader(blob);
    let [size, version, vendor, device] = r.words()?;
    let ours = size == 32 && version == 1 && vendor == id.vendor && device == id.device && r.0.get(..16)? == id.uuid;
    ours.then_some(blob)
}

/// Writes through a temporary file: the process is often killed.
fn save_cache(device: &ash::Device, cache: vk::PipelineCache, path: &Path) -> Result<(), String> {
    // SAFETY: valid device and cache (internally synchronised).
    let blob = unsafe { device.get_pipeline_cache_data(cache) }.map_err(|e| format!("{e:?}"))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, wrap_cache(&blob)).and_then(|()| std::fs::rename(&tmp, path)).map_err(|e| e.to_string())
}

// ---- background preparation ----

enum Status {
    Queued,
    Running,
    Ready(vk::Pipeline),
    Failed,
}

#[derive(Default)]
struct State {
    entries: HashMap<PipeKey, Status>,
    /// In the order the keys were first seen.
    queue: VecDeque<PipeKey>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    /// The cache holds pipelines the file does not.
    dirty: AtomicBool,
    workers: AtomicUsize,
    built: AtomicUsize,
    skipped: AtomicUsize,
    failed: AtomicUsize,
}

/// What a worker thread needs to rebuild a listed pipeline.
struct Worker {
    device: ash::Device,
    layout: vk::PipelineLayout,
    cache: vk::PipelineCache,
    dynamic_vi: bool,
    /// Modules of the shaders loaded at device creation, by id.
    modules: HashMap<u64, vk::ShaderModule>,
    /// Disk cache of the run-time translations.
    rt_dir: PathBuf,
    shared: Arc<Shared>,
    start: Instant,
    threads: usize,
}

impl Worker {
    /// The module of shader `id`, and whether it was created here (to destroy after use).
    fn module(&self, id: u64) -> Option<(vk::ShaderModule, bool)> {
        if let Some(&m) = self.modules.get(&id) {
            return Some((m, false));
        }
        // The `.meta` is written after the SPIR-V: without it the pair may be half written.
        if !self.rt_dir.join(format!("{id:016x}.meta")).is_file() {
            return None;
        }
        let spv = std::fs::read(self.rt_dir.join(format!("{id:016x}.spv"))).ok()?;
        let words: Vec<u32> = spv.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
        if spv.len() % 4 != 0 || words.first() != Some(&0x0723_0203) {
            return None;
        }
        // SAFETY: valid device and SPIR-V words.
        let m = unsafe { self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None) }.ok()?;
        Some((m, true))
    }

    /// `None`: a shader is missing.
    fn prepare(&self, key: &PipeKey) -> Option<Result<vk::Pipeline, String>> {
        let vs = self.module(key.vs)?;
        let ps = if key.ps == 0 { None } else { Some(self.module(key.ps)) };
        let result = match ps {
            Some(None) => None,
            _ => Some(build(&self.device, self.layout, self.cache, vs.0, ps.flatten().map(|p| p.0), key, self.dynamic_vi)),
        };
        for (m, owned) in [Some(vs), ps.flatten()].into_iter().flatten() {
            if owned {
                // SAFETY: created above; a pipeline does not keep its modules.
                unsafe { self.device.destroy_shader_module(m, None) };
            }
        }
        result
    }

    fn run(&self) {
        // SAFETY: plain system call; on Linux it changes the calling thread only.
        unsafe { libc::nice(10) };
        loop {
            let key = {
                let mut st = self.shared.state.lock().unwrap();
                let Some(key) = st.queue.pop_front() else { break };
                match st.entries.get_mut(&key) {
                    Some(s @ Status::Queued) => *s = Status::Running,
                    _ => continue, // the render thread took it
                }
                key
            };
            let result = self.prepare(&key);
            let mut st = self.shared.state.lock().unwrap();
            match result {
                Some(Ok(p)) => {
                    self.shared.built.fetch_add(1, Ordering::Relaxed);
                    st.entries.insert(key, Status::Ready(p));
                }
                Some(Err(e)) => {
                    self.shared.failed.fetch_add(1, Ordering::Relaxed);
                    crate::native::warn_once(&format!("pipeline preparation: {e}"));
                    st.entries.insert(key, Status::Failed);
                }
                None => {
                    self.shared.skipped.fetch_add(1, Ordering::Relaxed);
                    st.entries.remove(&key);
                }
            }
            drop(st);
            self.shared.cv.notify_all();
        }
        if self.shared.workers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.dirty.store(true, Ordering::Release);
            if crate::native::fps_enabled() {
                let n = |c: &AtomicUsize| c.load(Ordering::Relaxed);
                eprintln!(
                    "[gpu] pipeline preparation: {} built, {} without SPIR-V, {} failed, in {:.2} s ({} threads)",
                    n(&self.shared.built),
                    n(&self.shared.skipped),
                    n(&self.shared.failed),
                    self.start.elapsed().as_secs_f64(),
                    self.threads
                );
            }
        }
    }
}

// ---- the render thread's side ----

pub(crate) struct Pipes {
    device: ash::Device,
    layout: vk::PipelineLayout,
    dynamic_vi: bool,
    cache: vk::PipelineCache,
    ready: FxMap<PipeKey, vk::Pipeline>,
    shared: Arc<Shared>,
    /// The list file, open for appending, and the keys it holds.
    list: Option<std::fs::File>,
    listed: HashSet<PipeKey>,
}

impl Pipes {
    pub(crate) fn new(device: &ash::Device, layout: vk::PipelineLayout, dynamic_vi: bool) -> Pipes {
        Pipes { device: device.clone(), layout, dynamic_vi, cache: vk::PipelineCache::null(), ready: Default::default(), shared: Default::default(), list: None, listed: HashSet::new() }
    }

    /// Loads what earlier runs left in `<shader_dir>/pipelines/`, starts preparing the listed pipelines and
    /// saving the cache. `modules` are the shaders loaded at device creation, `rt_dir` the translation cache.
    pub(crate) fn open(&mut self, shader_dir: &Path, rt_dir: &Path, id: DeviceIdentity, modules: HashMap<u64, vk::ShaderModule>) {
        if std::env::var_os("WN_NO_PIPE_CACHE").is_some() {
            return;
        }
        let dir = shader_dir.join("pipelines");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("[gpu] pipeline cache: {}: {e}", dir.display());
            return;
        }
        let path = dir.join("vk-cache.bin");
        let file = std::fs::read(&path).unwrap_or_default();
        let blob = unwrap_cache(&file, &id).unwrap_or_default();
        let create = |data: &[u8]| {
            // SAFETY: valid device; `data` is empty or a blob this device and driver wrote.
            unsafe { self.device.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default().initial_data(data), None) }
        };
        match create(blob).or_else(|_| create(&[])) {
            Ok(c) => self.cache = c,
            Err(e) => {
                eprintln!("[gpu] vkCreatePipelineCache: {e:?}");
                return;
            }
        }
        let (device, cache, shared) = (self.device.clone(), self.cache, self.shared.clone());
        let saver = std::thread::Builder::new().name("pipe-save".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_secs(10));
            if shared.dirty.swap(false, Ordering::AcqRel) {
                if let Err(e) = save_cache(&device, cache, &path) {
                    crate::native::warn_once(&format!("pipeline cache not saved: {e}"));
                }
            }
        });
        if let Err(e) = saver {
            eprintln!("[gpu] pipeline cache saver: {e}");
        }
        // Diagnostic shader sources replace the translations: nothing to prepare or to remember.
        if std::env::var_os("WN_RT_GLSL_OVERRIDE").is_some() || std::env::var_os("WN_RT_GLSL_DIR").is_some() {
            return;
        }
        let name = if self.dynamic_vi { "keys-dyn.bin" } else { "keys-static.bin" };
        let (keys, file) = match open_list(&dir.join(name), crate::shaders::RT_CACHE_VERSION, self.dynamic_vi) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("[gpu] pipeline list: {e}");
                return;
            }
        };
        self.list = Some(file);
        self.listed = keys.iter().cloned().collect();
        if crate::native::fps_enabled() {
            eprintln!("[gpu] pipeline cache: {} bytes loaded, {} keys listed", blob.len(), keys.len());
        }
        if keys.is_empty() {
            return;
        }
        {
            let mut st = self.shared.state.lock().unwrap();
            st.entries = keys.iter().map(|k| (k.clone(), Status::Queued)).collect();
            st.queue = keys.into();
        }
        // Two cores are left to the game.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2).max(1));
        self.shared.workers.store(threads, Ordering::Release);
        let start = Instant::now();
        for i in 0..threads {
            let w = Worker {
                device: self.device.clone(),
                layout: self.layout,
                cache: self.cache,
                dynamic_vi: self.dynamic_vi,
                modules: modules.clone(),
                rt_dir: rt_dir.to_path_buf(),
                shared: self.shared.clone(),
                start,
                threads,
            };
            if let Err(e) = std::thread::Builder::new().name(format!("pipe-prep-{i}")).spawn(move || w.run()) {
                eprintln!("[gpu] pipeline preparation thread: {e}");
                self.shared.workers.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    /// The pipeline of `key`, when the render thread already has it.
    pub(crate) fn ready(&self, key: &PipeKey) -> Option<vk::Pipeline> {
        self.ready.get(key).copied()
    }

    /// The pipeline of `key`, which the render thread does not have yet: the prepared one, after waiting for it if a
    /// worker is building it, else built here from `vs` and `ps`. Never skips a draw.
    pub(crate) fn get(&mut self, key: &PipeKey, vs: vk::ShaderModule, ps: Option<vk::ShaderModule>) -> Result<vk::Pipeline, String> {
        let start = Instant::now();
        let mut cause = "unknown";
        let mut prepared = None;
        {
            let mut st = self.shared.state.lock().unwrap();
            while matches!(st.entries.get(key), Some(Status::Running)) {
                cause = "running";
                st = self.shared.cv.wait(st).unwrap();
            }
            match st.entries.get_mut(key) {
                Some(Status::Ready(p)) => prepared = Some(*p),
                Some(s @ Status::Queued) => {
                    cause = "queued";
                    *s = Status::Running;
                }
                _ => {}
            }
        }
        let pipe = match prepared {
            Some(p) => p,
            None => {
                let p = build(&self.device, self.layout, self.cache, vs, ps, key, self.dynamic_vi);
                if let Some(s) = self.shared.state.lock().unwrap().entries.get_mut(key) {
                    *s = p.as_ref().map_or(Status::Failed, |&p| Status::Ready(p));
                }
                let p = p?;
                self.shared.dirty.store(true, Ordering::Release);
                if let Some(f) = &mut self.list {
                    if self.listed.insert(key.clone()) {
                        if let Err(e) = f.write_all(&encode_record(key)) {
                            crate::native::warn_once(&format!("pipeline list not written: {e}"));
                        }
                    }
                }
                p
            }
        };
        let ms = start.elapsed().as_secs_f64() * 1e3;
        if ms > 5.0 && crate::native::fps_enabled() {
            let what = if prepared.is_some() { "waited for" } else { "built on the render thread" };
            eprintln!("[gpu] pipeline {what} at frame {} in {ms:.1} ms ({cause})", crate::native::frame());
        }
        self.ready.insert(key.clone(), pipe);
        Ok(pipe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(vs: u64) -> PipeKey {
        PipeKey {
            vs,
            ps: 0xFEDC_BA98_7654_3210,
            attrs: vec![(0, 1, 37, 12)],
            bindings: vec![(1, 32)],
            topology: 3,
            blend: 0x0706_0706,
            colours: [(37, 15), (97, 7), (0, 0), (0, 0)],
            ncolours: 2,
            depth_fmt: 130,
            depth: Some((true, false, 3)),
            stencil: Some([(1, 2, 3, 4), (5, 6, 7, 0)]),
            cull: (false, true, true),
            depth_bias: true,
            samples: 4,
        }
    }

    fn list(keys: &[PipeKey]) -> Vec<u8> {
        let mut data = list_header(10, true);
        keys.iter().for_each(|k| data.extend(encode_record(k)));
        data
    }

    #[test]
    fn list_round_trip() {
        let plain = PipeKey { ps: 0, attrs: Vec::new(), bindings: Vec::new(), depth: None, stencil: None, ..key(2) };
        let data = list(&[key(1), plain.clone(), key(1)]);
        let (keys, valid) = decode_list(&data, 10, true);
        assert_eq!(keys, vec![key(1), plain]);
        assert_eq!(valid, data.len());
    }

    #[test]
    fn list_truncated_tail() {
        let whole = list(&[key(1)]).len();
        let data = list(&[key(1), key(2)]);
        for cut in [whole + 2, whole + 40, data.len() - 1] {
            assert_eq!(decode_list(&data[..cut], 10, true), (vec![key(1)], whole));
        }
    }

    #[test]
    fn list_other_version() {
        let data = list(&[key(1)]);
        assert_eq!(decode_list(&data, 11, true), (Vec::new(), 0));
        assert_eq!(decode_list(&data, 10, false), (Vec::new(), 0));
        let mut other = data.clone();
        other[4] += 1;
        assert_eq!(decode_list(&other, 10, true), (Vec::new(), 0));
    }

    #[test]
    fn cache_of_another_device_is_refused() {
        let id = DeviceIdentity { vendor: 0x10DE, device: 0x2520, uuid: [7; 16] };
        let mut blob = Vec::new();
        put(&mut blob, &[32, 1, id.vendor, id.device]);
        blob.extend(id.uuid);
        blob.extend([1, 2, 3]);
        let file = wrap_cache(&blob);
        assert_eq!(unwrap_cache(&file, &id), Some(&blob[..]));
        assert_eq!(unwrap_cache(&file, &DeviceIdentity { vendor: 0x8086, ..id }), None);
        assert_eq!(unwrap_cache(&file, &DeviceIdentity { device: 1, ..id }), None);
        assert_eq!(unwrap_cache(&file, &DeviceIdentity { uuid: [8; 16], ..id }), None);
        assert_eq!(unwrap_cache(&file[..file.len() - 1], &id), None);
        assert_eq!(unwrap_cache(&wrap_cache(&blob[..20]), &id), None);
        assert_eq!(unwrap_cache(b"", &id), None);
    }
}
