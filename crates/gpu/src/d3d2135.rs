//! Direct3D of XDK 2135 (launch era, Geometry Wars Retro Evolved). Every offset is followed by the address of the
//! instruction of that title's code that shows it.
//!
//! The register shadows are packed by blocks: the state flush 0x8203CE00 hands each block to 0x8203BA28, which
//! writes register `base + i` from `block + 4 i` (0x8203BAC0).

use crate::layout::{Layout, ShaderObjects, StreamOffset, SurfaceSize};

pub const LAYOUT: Layout = Layout {
    build: "2135",
    fence_mailbox: 0x2890,       // BlockUntilFence: 8203830C lwz r10, 10384; set at 82038CD4
    next_fence: 0x289C,          // 82038310 lwz r11, 10396
    ring_cursor: 0,              // mailbox word 1 = dev[0] | lap: 82038E10..82038E24, fence packet 820380DC
    ring_lap: 0x36B4,            // 82038E10 lwz r11, 14004
    in_flight: 0x28FC,           // BlockUntilIdle spins on it: 82038B1C lwz r11, 10492
    vb_address: 12,              // CreateVertexBuffer: 8203176C stw r9, 12
    vb_size: 16,                 // 8203177C stw r11, 16
    tex_fetch: 16,               // SetTexture copies header +16.. into the fetch constant: 82035ED8, 82035F10
    surf_surface_info: 48,       // CreateRenderTarget: 82035CFC stw r7, 48
    surf_color_info: 52,         // 82035D28 / 82035DA8 stw, 52
    surf_size: 24,               // 82035CE0 stw r4, 24
    surf_size_packing: SurfaceSize::Fetch, // 82035C80 rlwimi r4, r5, 13, 6, 18
    surf_extra: None,
    surf_format: None,
    index_buffer: None,          // no indexed draw and no `SetIndices` in the title
    vertex_decl: 0x2C90,         // SetVertexDeclaration: 82033DF0 stw r4, 11408
    pixel_shader: 0x3290,        // SetPixelShader: 820336AC stw r31, 12944
    // The internal slot (the one the flush reads); the public one is 0x4FE8 (82033A24 stw r31, 20456).
    vertex_shader: 0x3294,       // 820338C8 stw r31, 12948
    stream_vb: 0x3110,           // SetStreamSource: 82030460 stw r29, 4(dev + 12556 + 8 s)
    stream_vb_step: 8,           // 82030420 slwi r11, r28, 3
    stream_stride: 0x3190,       // 8203046C stb r11, 12688
    stream_offset: StreamOffset::At(0x310C), // 82030468 stw r27, 0(dev + 12556 + 8 s)
    vertex_fetch0: 0x778,        // 8203BD14..8203BDA0: from dev + 1916 - 4, 8 bytes lower per stream
    render_targets: 0x30F8,      // SetRenderTarget: 8203090C..82030950, (3134 + i) * 4
    depth_stencil: 0x3108,       // SetDepthStencilSurface: 82030CAC stw r30, 12552
    fetch_constants: 0x480,      // SetTexture: 82035ED0..82035EE8, (48 + s) * 24
    vs_constants: 0x780,         // flush of registers 0x4000: 8203CEA4 addi r6, r31, 1920
    ps_constants: 0x1780,        // 0x4400: 8203CEC8 addi r6, r31, 6016
    bool_constants: 0x2780,      // 0x4900, 40 registers: 8203CF18 lis r4, -256, 8203CF1C addi r6, r31, 10112
    rb_surface_info: 0x2CC0,     // 82030850 stw r8, 11456
    rb_color_info: 0x2CC4,       // 820309A0 stwx r5, (2865 + index) * 4
    rb_depth_info: 0x2CC8,       // 82030CEC stw r10, 11464
    window_scissor_tl: 0x2D04,   // 82030168 stw r11, 11524
    window_scissor_br: 0x2D08,   // 8203016C stw r10, 11528
    rb_color_mask: 0x2D1C,       // SetRenderState_ColorWriteEnable: 8202EBD8 stw r10, 11548
    rb_stencilrefmask_bf: 0x2D3C, // block 0x2100 at dev + 11532: 8203CF74, register 0x210C
    rb_stencilrefmask: 0x2D40,   // same block, register 0x210D
    vport: 0x2D48,               // SetViewport: 8203033C..82030370 stfs, 11592..11612
    rb_depthcontrol: 0x2D74,     // SetRenderState_ZEnable: 8202E568 stw r10, 11636
    rb_blendcontrol0: 0x2D78,    // SetRenderState_SrcBlend: 8202E088 stw r10, 11640
    rb_colorcontrol: 0x2D7C,     // SetRenderState_AlphaFunc: 8202E3FC stw r10, 11644
    pa_su_sc_mode_cntl: 0x2D88,  // block 0x2200 at dev + 11636 (8203CFC8), getter 8202DEB0 lwz r11, 11656
    pa_cl_vte_cntl: 0x2D8C,      // 8202F1A4 stw r11, 11660
    pa_su_poly_offset: Some(0x2E90), // state flush: 8203CE80 addi r6, r31, 11920, 8203CE84 li r5, 9088 (0x2380)
    viewport_args: 0x3208,       // SetViewport: 820302A4..820302CC
    viewport_args_int: true,     // stw for x, y, w, h; stfs for minz, maxz
    viewport_rect: 0x3220,       // 82030108..82030118 (left, top, right, bottom)
    resolve_clear_colour_pointer: true, // Resolve: 8203689C..820368BC, 82032F38 passes a stack vector
    // CreatePixelShader 82033C68 (virtual part to obj + 52), 82033CC8 (code at obj + 12); CreateVertexShader
    // 82033D50 (obj + 592), 820337E8 (code at obj + 40).
    shader_objects: ShaderObjects::Container { ps_container: 52, ps_code: 12, vs_container: 592, vs_code: 40 },
};
