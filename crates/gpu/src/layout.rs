//! Where a Direct3D build keeps its state: the offsets of the device structure and of the resource headers the
//! native side reads. One [`Layout`] per XDK build ([`crate::d3d17559`], [`crate::d3d2135`]), chosen from what the
//! signatures found (`tools/run`); nothing else in this crate knows an offset of D3D's structures.
//!
//! The layout in use is per guest thread, like the device slot: two builds can share the process (xam's D3D next to
//! the title's), and every entry into the native side goes through a shim that selects its module's.

use std::cell::Cell;

/// Surface header: how width and height are packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceSize {
    /// Bits 18-31 width - 1, bits 3-17 height - 1.
    Packed,
    /// As dword 2 of a texture fetch constant: bits 0-12 width - 1, bits 13-25 height - 1.
    Fetch,
}

/// How `SetStreamSource` keeps the byte offset of stream `s`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamOffset {
    /// Not kept: the size left after it is in dword 1 of the vertex fetch constant at `dev + this - 8 s`.
    Remaining(u32),
    /// The offset itself, at `dev + this + 8 s`.
    At(u32),
}

/// What a shader object keeps of its shader (read when it was not seen being created).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderObjects {
    /// XDK 17559 / 21173: a type word first (6 vertex, 7 pixel), see `shaders.rs`.
    TypeWord,
    /// XDK 2135: no type word, the virtual part of the container is copied into the object and the microcode into
    /// GPU memory.
    Container { ps_container: u32, ps_code: u32, vs_container: u32, vs_code: u32 },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    pub build: &'static str,

    // Fences and ring bookkeeping of the device (`native::complete_fences`).
    /// Pointer to the fence mailbox (word 0: last completed fence).
    pub fence_mailbox: u32,
    /// The next fence number D3D will wait for.
    pub next_fence: u32,
    /// D3D's ring write cursor (guest address; 0 outside a command space) and lap count.
    pub ring_cursor: u32,
    pub ring_lap: u32,
    /// Count of submissions in flight (`BlockUntilIdle` spins until it is zero).
    pub in_flight: u32,

    // Resource headers.
    /// Vertex buffer header: the two dwords of a Xenos vertex fetch constant.
    pub vb_address: u32,
    pub vb_size: u32,
    /// Texture header: the 6-dword Xenos fetch constant starts here.
    pub tex_fetch: u32,
    /// Surface header: `RB_SURFACE_INFO`, then `RB_COLOR_INFO` / `RB_DEPTH_INFO`, then the size.
    pub surf_surface_info: u32,
    pub surf_color_info: u32,
    pub surf_size: u32,
    pub surf_size_packing: SurfaceSize,
    /// Words decoded for the logs only, where the build has them.
    pub surf_extra: Option<u32>,
    pub surf_format: Option<u32>,

    // Bindings and constants of the device.
    pub index_buffer: Option<u32>,
    pub vertex_decl: u32,
    pub pixel_shader: u32,
    pub vertex_shader: u32,
    /// Vertex buffer object of stream `s`: `dev + stream_vb + stream_vb_step * s`.
    pub stream_vb: u32,
    pub stream_vb_step: u32,
    /// Stride in dwords, one byte per stream.
    pub stream_stride: u32,
    pub stream_offset: StreamOffset,
    /// Vertex fetch constant of stream 0 (stream `s` is 8 bytes lower per stream).
    pub vertex_fetch0: u32,
    /// Current render target `i`: `dev + render_targets + 4 i`.
    pub render_targets: u32,
    pub depth_stencil: u32,
    /// Fetch constants: `dev + fetch_constants + 24 * slot`.
    pub fetch_constants: u32,
    /// 256 big-endian float4 each.
    pub vs_constants: u32,
    pub ps_constants: u32,
    /// 8 words of boolean constants, then 32 of loop constants.
    pub bool_constants: u32,

    // Xenos register shadows.
    pub rb_surface_info: u32,
    pub rb_color_info: u32,
    pub rb_depth_info: u32,
    pub window_scissor_tl: u32,
    pub window_scissor_br: u32,
    pub rb_color_mask: u32,
    pub rb_stencilrefmask_bf: u32,
    pub rb_stencilrefmask: u32,
    /// Six floats: x, y, z scale and offset.
    pub vport: u32,
    pub rb_depthcontrol: u32,
    pub rb_blendcontrol0: u32,
    pub rb_colorcontrol: u32,
    pub pa_su_sc_mode_cntl: u32,
    pub pa_cl_vte_cntl: u32,
    /// `PA_SU_POLY_OFFSET_FRONT_SCALE` (0x2380), then front offset, back scale, back offset: four floats.
    pub pa_su_poly_offset: Option<u32>,
    /// `SetViewport` arguments as stored (logs only): x, y, width, height, minz, maxz.
    pub viewport_args: u32,
    /// The first four are ints (else floats).
    pub viewport_args_int: bool,
    /// Scissor/viewport rectangle as ints (logs only).
    pub viewport_rect: u32,

    /// `Resolve`'s `pClearColor` argument is read as a pointer to four floats (else as a `D3DCOLOR` value).
    pub resolve_clear_colour_pointer: bool,
    pub shader_objects: ShaderObjects,
}

thread_local! {
    static CURRENT: Cell<&'static Layout> = const { Cell::new(&crate::d3d17559::LAYOUT) };
}

/// Selects the layout of the calling thread's D3D (with [`crate::native::set_device_slot`]).
pub fn set(layout: &'static Layout) {
    CURRENT.set(layout);
}

/// The layout of the calling thread's D3D (17559 when none was selected).
pub fn current() -> &'static Layout {
    CURRENT.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{d3d17559, d3d2135};

    #[test]
    fn layout_is_per_thread() {
        assert_eq!(current(), &d3d17559::LAYOUT);
        set(&d3d2135::LAYOUT);
        assert_eq!(current().build, "2135");
        std::thread::spawn(|| assert_eq!(current().build, "17559")).join().unwrap();
        set(&d3d17559::LAYOUT);
    }

    #[test]
    fn register_shadows_of_2135_follow_the_register_blocks() {
        // The state flush (guest 0x8203CE00) writes register `base + i` from `block + 4 i`.
        let l = &d3d2135::LAYOUT;
        let at = |block: u32, base: u32, reg: u32| block + 4 * (reg - base);
        assert_eq!(l.rb_color_info, at(l.rb_surface_info, 0x2000, 0x2001));
        assert_eq!(l.rb_depth_info, at(l.rb_surface_info, 0x2000, 0x2002));
        for (o, reg) in [(l.rb_color_mask, 0x2104), (l.rb_stencilrefmask_bf, 0x210C), (l.rb_stencilrefmask, 0x210D), (l.vport, 0x210F)] {
            assert_eq!(o, at(0x2D0C, 0x2100, reg), "{reg:#x}");
        }
        for (o, reg) in [(l.rb_depthcontrol, 0x2200), (l.rb_blendcontrol0, 0x2201), (l.rb_colorcontrol, 0x2202), (l.pa_su_sc_mode_cntl, 0x2205), (l.pa_cl_vte_cntl, 0x2206)] {
            assert_eq!(o, at(0x2D74, 0x2200, reg), "{reg:#x}");
        }
    }
}
