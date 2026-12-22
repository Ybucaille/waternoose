//! Direct3D build 17559 (the boot animation's; dash, xam and Far Cry 3's 21173 share it): its [`Layout`], and the
//! hardware and data-section addresses the native side needs.

use crate::layout::{Layout, ShaderObjects, StreamOffset, SurfaceSize};

/// `CP_RB_WPTR` in the GPU register window (plain guest memory): the ring write pointer D3D stores (every build).
pub const CP_RB_WPTR: u32 = 0x7FC8_0714;
/// Size of a fetch constant (hardware).
pub const FETCH_CONSTANT_SIZE: u32 = 24;

/// Found in the guest code of `SetViewport` 0x980245B0, `SetScissorRect` 0x98023FE8 + 0x98021A38, the internal
/// `SetRenderTarget` 0x98024948, the render-state setters, `SetStreamSource` (0x836611B0 in Far Cry 3, which also
/// inlines the binding setters at some call sites: the device's slots are the truth) and the boolean constant
/// setters (`SetVertexShaderConstantB` 0x8365E010 sets bit `i % 32` of the word `i / 32` at `dev + 0x2780`, the pixel
/// one 0x8365E070 at `dev + 0x2790`: registers 0x4900-0x4907, 128 per stage, the microcode indexes the 256 together;
/// the loop constants 0x4908-0x4927 follow, vertex ids 0-15 at `dev + 0x27A0`, pixel ids 16-31 at `dev + 0x27E0`).
pub const LAYOUT: Layout = Layout {
    build: "17559",
    fence_mailbox: 0x2B10,
    next_fence: 0x2B1C,
    ring_cursor: 0x3BD8,
    ring_lap: 0x3BDC,
    in_flight: 0x2B90,
    vb_address: 24,
    vb_size: 28,
    tex_fetch: 28,
    // `CreateRenderTarget` objects.
    surf_surface_info: 24,
    surf_color_info: 28,
    surf_size: 36,
    surf_size_packing: SurfaceSize::Packed,
    // Depth surfaces only: copied to `dev+0x2940` by `SetDepthStencilSurface` (1 on the 17559 depth surfaces).
    surf_extra: Some(32),
    // D3D format word (`0x28280186` colour, `0x2D200196` depth).
    surf_format: Some(40),
    index_buffer: Some(0x320C),
    vertex_decl: 0x2FD0,
    pixel_shader: 0x330C,
    vertex_shader: 0x3310,
    stream_vb: 0x3224,
    stream_vb_step: 4,
    stream_stride: 0x3268,
    stream_offset: StreamOffset::Remaining(0x77C),
    vertex_fetch0: 0x778,
    render_targets: 0x3210,
    depth_stencil: 0x3220,
    fetch_constants: 0x480,
    vs_constants: 0x780,
    ps_constants: 0x1780,
    bool_constants: 0x2780,
    rb_surface_info: 0x2880,
    rb_color_info: 0x2884,
    rb_depth_info: 0x2888,
    window_scissor_tl: 0x28C4,
    window_scissor_br: 0x28C8,
    rb_color_mask: 0x28DC,
    // Reference bits 0-7, mask 8-15, write mask 16-23.
    rb_stencilrefmask_bf: 0x28FC,
    rb_stencilrefmask: 0x2900,
    vport: 0x2908,
    rb_depthcontrol: 0x2934,
    // The final value (blend disabled stores `0x00010001`).
    rb_blendcontrol0: 0x2938,
    rb_colorcontrol: 0x293C,
    pa_su_sc_mode_cntl: 0x2948,
    pa_cl_vte_cntl: 0x294C,
    // Far Cry 3: `SetRenderState_SlopeScaleDepthBias` 0x8365F8F8 stores 16 x the value at 0x2A50 / 0x2A58,
    // `SetRenderState_DepthBias` 0x8365F9C0 the value itself at 0x2A54 / 0x2A5C; both set the enable bits
    // 11 and 12 of `pa_su_sc_mode_cntl` when non zero.
    pa_su_poly_offset: Some(0x2A50),
    viewport_args: 0x32E0,
    viewport_args_int: false,
    viewport_rect: 0x32FC,
    resolve_clear_colour_pointer: false,
    shader_objects: ShaderObjects::TypeWord,
};

// Read-only globals of D3D's data section used by `SetViewport` and the default viewport of a render target (boot
// animation's addresses, logs only).
/// Default viewport applied by the internal `SetRenderTarget` (via 0x980248B8 and 0x98024818): ints x, y,
/// width, height, floats minz, maxz; `SetViewport` clamps it to the size of the target.
pub const DEFAULT_VIEWPORT: u32 = 0x9800_2AA0;
/// The 4 ints copied to `dev+0x32FC` by that same function (default scissor rectangle).
pub const DEFAULT_RECT: u32 = 0x9800_2AB8;
/// The float 0.5 `SetViewport` multiplies width and height by to get the `PA_CL_VPORT_*SCALE` values.
pub const HALF: u32 = 0x9800_2204;
