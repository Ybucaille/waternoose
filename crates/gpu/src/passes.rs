//! `WN_DUMP_PASSES=<frame>[,<frame>]` (with `--dump-frames <dir>`): every Resolve destination, and every float render
//! target after each run of draws that writes it, saved in order as `pass-<frame>-<n>-<what>-<key>.png`, with one log
//! line per run (shaders, render state, textures) and the raw min/max/mean of each image.

use crate::decode::Shadows;
use crate::native::frame;
use crate::res::Kind;
use crate::vk::Gpu;
use ash::vk;
use std::sync::{Mutex, OnceLock};

/// What makes two draws part of the same run.
#[derive(Clone, PartialEq)]
pub(crate) struct PassSig {
    pub colour: Vec<u32>,
    pub depth: Option<u32>,
    pub vs: u32,
    pub ps: u32,
    pub blend: u32,
    pub mask: u32,
    pub depth_control: u32,
    pub stencil_ref_mask: u32,
}

struct Run {
    sig: PassSig,
    draws: u32,
}

static RUN: Mutex<Option<Run>> = Mutex::new(None);
static SEQ: Mutex<(u64, u32)> = Mutex::new((0, 0));

pub(crate) fn active() -> bool {
    static F: OnceLock<Vec<u64>> = OnceLock::new();
    let f = F.get_or_init(|| std::env::var("WN_DUMP_PASSES").map_or_else(|_| Vec::new(), |v| v.split(',').filter_map(|n| n.trim().parse().ok()).collect()));
    !f.is_empty() && f.contains(&frame())
}

fn next_seq() -> u32 {
    let mut s = SEQ.lock().unwrap();
    if s.0 != frame() {
        *s = (frame(), 0);
    }
    s.1 += 1;
    s.1
}

impl Gpu {
    /// A float target wide enough to hold a scene: dumped at every change of shader or state, not only of target.
    fn pass_scene_target(&self, key: u32) -> bool {
        self.images.get(&key).is_some_and(|i| i.width >= 640 && i.format == vk::Format::R16G16B16A16_SFLOAT)
    }

    /// Called before a draw: closes the previous run if this one differs. Returns `true` when a run starts.
    pub(crate) fn pass_draw(&mut self, sig: PassSig) -> bool {
        let mut run = RUN.lock().unwrap().take();
        if let Some(r) = run.as_mut() {
            let same_target = r.sig.colour == sig.colour && r.sig.depth == sig.depth;
            let scene = sig.colour.first().is_some_and(|&k| self.pass_scene_target(k));
            if same_target && (!scene || r.sig == sig) {
                r.draws += 1;
                *RUN.lock().unwrap() = run;
                return false;
            }
        }
        let new_target = run.as_ref().is_none_or(|r| r.sig.colour != sig.colour);
        if let Some(r) = run {
            self.pass_close(r);
        }
        if new_target {
            // The content the run starts from.
            for &k in &sig.colour {
                if self.pass_scene_target(k) {
                    self.pass_image(k, "before");
                }
            }
        }
        *RUN.lock().unwrap() = Some(Run { sig, draws: 1 });
        true
    }

    /// Closes the open run (before a Clear, a Resolve or the Swap).
    pub(crate) fn pass_flush(&mut self) {
        let run = RUN.lock().unwrap().take();
        if let Some(r) = run {
            self.pass_close(r);
        }
    }

    fn pass_close(&mut self, r: Run) {
        eprintln!("[pass] end of run: {} draws, ps {:#x} vs {:#x}", r.draws, r.sig.ps, r.sig.vs);
        for k in r.sig.colour {
            self.pass_image(k, "after");
        }
    }

    /// The log line of a colour Resolve: the surface asked for and the one its content is taken from.
    pub(crate) fn pass_resolve_source(&self, asked: u32, from: u32, scale: (u32, u32), float_bits: bool) {
        let desc = |k: u32| {
            if k >= 0xFFFF_0000 {
                return format!("{k:#x}");
            }
            let h = crate::decode::read_surface_header(k);
            format!("{k:#x} {}x{} surface_info {:#x} color_info {:#x} (base {:#x} format {} x{})", h.width, h.height, h.surface_info, h.color_info, h.color_info & 0xFFF, h.colour_format(), h.samples())
        };
        eprintln!("[pass] resolve asks {}; from {} scale {scale:?} float bits {float_bits}", desc(asked), desc(from));
    }

    /// The log line of the run that starts with this draw.
    pub(crate) fn pass_describe(&self, sig: &PassSig, textures: &[(u32, u32, i32)]) {
        let idx = |a: u32| self.shaders.get(&a).map_or(-1, |s| i64::from(s.index));
        let desc = |k: u32| self.images.get(&k).map_or_else(|| format!("{k:#x}?"), |i| format!("{k:#x} {}x{} {:?} x{}{}{}", i.width, i.height, i.format, i.samples, if i.resolved { " resolved" } else { "" }, if i.resolve_exp != 0 { format!(" exp {}", i.resolve_exp) } else { String::new() }));
        let sh = Shadows { blend_control0: sig.blend, depth_control: sig.depth_control, stencil_ref_mask: sig.stencil_ref_mask, ..Default::default() };
        eprintln!(
            "[pass] run ps {:#x} (S{}) vs {:#x} (S{}) colour [{}] depth {} blend {:#x} {:?} mask {:#x} z test {} write {} func {} stencil {:?} masks {:?}",
            sig.ps,
            idx(sig.ps),
            sig.vs,
            idx(sig.vs),
            sig.colour.iter().map(|&k| desc(k)).collect::<Vec<_>>().join(", "),
            sig.depth.map_or_else(|| "none".into(), desc),
            sig.blend,
            sh.blend(),
            sig.mask,
            sh.z_enable(),
            sh.z_write(),
            sh.z_func(),
            sh.stencil(),
            sh.stencil_masks()[0],
        );
        for &(slot, k, exp_adjust) in textures {
            let base = if k < 0xFD00_0000 && k != 0 { crate::decode::read_texture_header(k).base } else { 0 };
            let bits = if self.images.get(&k).is_some_and(|i| i.float_bits) { " as 7e3 bits" } else { "" };
            eprintln!("[pass]     slot {slot}: {} base {base:#x} exp_adjust {exp_adjust}{bits}", desc(k));
        }
    }

    /// Copies image `key` in its own submission, logs the statistics of its raw values and writes it as the next PNG.
    pub(crate) fn pass_image(&mut self, key: u32, what: &str) {
        if let Err(e) = self.try_pass_image(key, what) {
            eprintln!("[pass] {what} {key:#x}: {e}");
        }
    }

    fn try_pass_image(&mut self, key: u32, what: &str) -> Result<(), String> {
        let Some(i) = self.images.get(&key) else { return Ok(()) };
        let (w, h, fmt) = (i.width.min(crate::vk::WIDTH), i.height.min(crate::vk::HEIGHT), i.format);
        let texel = match fmt {
            vk::Format::R16G16B16A16_SFLOAT => 8,
            vk::Format::R32_SFLOAT | vk::Format::R16G16_SFLOAT | vk::Format::R8G8B8A8_UNORM | vk::Format::A2B10G10R10_UNORM_PACK32 => 4,
            _ => return Err(format!("format {fmt:?} not dumped")),
        };
        if self.dump_dir.is_none() || i.samples > 1 || matches!(i.kind, Kind::Depth { .. }) || w < 40 {
            return Ok(());
        }
        self.ensure_recording()?;
        self.end_rendering();
        self.transition(key, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let (buf, p) = self.readback.ok_or("no readback buffer")?;
        let region = vk::BufferImageCopy::default().image_subresource(layers).image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
        let cmds = [self.cmd];
        // SAFETY: recording; the image is in TRANSFER_SRC; we wait for the fence.
        unsafe {
            self.device.cmd_copy_image_to_buffer(self.cmd, self.images[&key].image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf, &[region]);
            self.device.end_command_buffer(self.cmd).map_err(|e| e.to_string())?;
            self.r.recording = false;
            self.device.queue_submit(self.queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], self.fence).map_err(|e| e.to_string())?;
        }
        self.r.mark_submitted();
        self.wait_all_submitted()?;
        self.ensure_recording()?;
        // SAFETY: the buffer is HOST_COHERENT, mapped for its whole size, and the copy has completed.
        let raw = unsafe { std::slice::from_raw_parts(p, (w * h) as usize * texel) };
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        let (mut mn, mut mx, mut sum, mut nan) = ([f32::MAX; 4], [f32::MIN; 4], [0f64; 4], 0u32);
        for px in raw.chunks_exact(texel) {
            let word = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            let half = |k: usize| crate::vk::half_to_f32(u16::from_le_bytes([px[k], px[k + 1]]));
            let v: [f32; 4] = match fmt {
                vk::Format::R16G16B16A16_SFLOAT => [half(0), half(2), half(4), half(6)],
                vk::Format::R16G16_SFLOAT => [half(0), half(2), 0.0, 1.0],
                vk::Format::R32_SFLOAT => [f32::from_bits(word); 4],
                vk::Format::A2B10G10R10_UNORM_PACK32 => [(word & 0x3FF) as f32 / 1023.0, (word >> 10 & 0x3FF) as f32 / 1023.0, (word >> 20 & 0x3FF) as f32 / 1023.0, (word >> 30) as f32 / 3.0],
                _ => std::array::from_fn(|c| f32::from(px[c]) / 255.0),
            };
            for c in 0..4 {
                if v[c].is_finite() {
                    mn[c] = mn[c].min(v[c]);
                    mx[c] = mx[c].max(v[c]);
                    sum[c] += f64::from(v[c]);
                } else {
                    nan += 1;
                }
                rgba.push((v[c].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            }
        }
        let mean: Vec<f64> = sum.iter().map(|s| s / f64::from(w * h)).collect();
        let n = format!("pass-{}-{:04}-{what}-{key:x}", frame(), next_seq());
        eprintln!("[pass] {n} {fmt:?} {w}x{h}: min {mn:?} max {mx:?} mean {mean:.4?} non-finite {nan}");
        self.write_png_data(rgba, w, h, &n)
    }
}
