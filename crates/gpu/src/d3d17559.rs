//! Everything specific to Direct3D build 17559 (the boot animation's). Another build gets its own
//! table; nothing else in this crate knows an offset of the device structure.

/// `dev + 0x2B10`: pointer to the fence mailbox (word 0: last completed fence).
pub const DEV_FENCE_MAILBOX: u32 = 0x2B10;
/// `dev + 0x2B1C`: the next fence number D3D will wait for.
pub const DEV_NEXT_FENCE: u32 = 0x2B1C;
/// D3D's ring write cursor (guest address of the next dword; 0 outside a command space) and lap count.
pub const DEV_RING_CURSOR: u32 = 0x3BD8;
pub const DEV_RING_LAP: u32 = 0x3BDC;
/// `dev + 0x2B90`: count of submissions in flight (`BlockUntilIdle` spins until it is zero).
pub const DEV_IN_FLIGHT: u32 = 0x2B90;
/// `CP_RB_WPTR` in the GPU register window (plain guest memory): the ring write pointer D3D stores.
pub const CP_RB_WPTR: u32 = 0x7FC8_0714;

// Guest objects (resource headers).
/// Texture header: the 6-dword Xenos fetch constant starts here.
pub const TEX_FETCH: u32 = 28;
/// Vertex buffer header: `+24`/`+28` are the two dwords of a Xenos vertex fetch constant (address, size).
pub const VB_ADDRESS: u32 = 24;
pub const VB_SIZE: u32 = 28;
/// Surface header (`CreateRenderTarget`): `RB_SURFACE_INFO` value (pitch bits 0-13, MSAA bits 16-17).
pub const SURF_SURFACE_INFO: u32 = 24;
/// `RB_COLOR_INFO` (colour surface) or `RB_DEPTH_INFO` (depth surface) value, EDRAM base in bits 0-11.
pub const SURF_COLOR_INFO: u32 = 28;
/// Depth surfaces only: copied to `dev+0x2940` by `SetDepthStencilSurface` (1 on the 17559 depth surfaces).
pub const SURF_EXTRA: u32 = 32;
/// Packed size: bits 18-31 width - 1, bits 3-17 height - 1.
pub const SURF_SIZE: u32 = 36;
/// D3D format word (`0x28280186` colour, `0x2D200196` depth).
pub const SURF_FORMAT: u32 = 40;

// Device structure: bindings and constants.
/// The index buffer object bound by `SetIndices` (its guest body stores it here; some call sites inline the store).
pub const DEV_INDEX_BUFFER: u32 = 0x320C;
/// The vertex declaration, pixel shader and vertex shader objects bound by `SetVertexDeclaration`,
/// `SetPixelShader` and `SetVertexShader` (Far Cry 3 inlines the setters at some call sites, so the wrapped
/// hooks miss them: the device's slots are the truth).
pub const DEV_VERTEX_DECL: u32 = 0x2FD0;
pub const DEV_PIXEL_SHADER: u32 = 0x330C;
pub const DEV_VERTEX_SHADER: u32 = 0x3310;
/// `SetStreamSource` (0x836611B0 in Far Cry 3) stores, for stream `s`: the vertex buffer object at
/// `dev + 0x3224 + 4 s`, the stride in dwords as a byte at `dev + 0x3268 + s`, and the size left after the
/// offset in dword 1 of the vertex fetch constant at `dev + 0x77C - 8 s`.
pub const DEV_STREAM_VB: u32 = 0x3224;
pub const DEV_STREAM_STRIDE: u32 = 0x3268;
pub const DEV_STREAM_REMAINING: u32 = 0x77C;
/// Current render target `i` (internal `SetRenderTarget`): `dev + 0x3210 + 4*i`.
pub const DEV_RENDER_TARGETS: u32 = 0x3210;
/// Current depth-stencil surface (`SetDepthStencilSurface`).
pub const DEV_DEPTH_STENCIL: u32 = 0x3220;
/// Fetch constants: `dev + 0x480 + 24 * slot` (textures: slot = sampler index).
pub const DEV_FETCH_CONSTANTS: u32 = 0x480;
pub const FETCH_CONSTANT_SIZE: u32 = 24;
/// Vertex shader float constants, 256 big-endian float4.
pub const DEV_VS_CONSTANTS: u32 = 0x780;
/// Pixel shader float constants, 256 big-endian float4.
pub const DEV_PS_CONSTANTS: u32 = 0x1780;
/// Boolean constants (`SetVertexShaderConstantB` 0x8365E010 sets bit `i % 32` of the word `i / 32` at
/// `dev + 0x2780`, the pixel one `SetPixelShaderConstantB` 0x8365E070 at `dev + 0x2790`: registers 0x4900-0x4907,
/// 128 per stage, the microcode indexes the 256 together: pixel shaders use 128-255) followed by the loop constants (registers 0x4908-0x4927, 16 per stage: vertex ids 0-15 at `dev + 0x27A0`,
/// pixel ids 16-31 at `dev + 0x27E0`). `SetVertexShader` copies the shader object's own defaults (compiled loops) there.
pub const DEV_BOOL_CONSTANTS: u32 = 0x2780;

// Device structure: Xenos register shadows (all 32-bit; D3D also writes them to the ring as PM4, which
// the native side does not need). Found in the guest code of `SetViewport` 0x980245B0, `SetScissorRect`
// 0x98023FE8 + 0x98021A38, the internal `SetRenderTarget` 0x98024948 and the render-state setters.
/// `RB_SURFACE_INFO` (0x2000): copy of the colour surface's `+24` (set by 0x980248B8).
pub const DEV_RB_SURFACE_INFO: u32 = 0x2880;
/// `RB_COLOR_INFO` (0x2001): `+28` of render target 0.
pub const DEV_RB_COLOR_INFO: u32 = 0x2884;
/// `RB_DEPTH_INFO` (0x2002): `+28` of the depth surface.
pub const DEV_RB_DEPTH_INFO: u32 = 0x2888;
/// `PA_SC_WINDOW_SCISSOR_TL` (0x2081): left bits 0-14, top bits 16-30, bit 31 window-offset disable.
pub const DEV_PA_SC_WINDOW_SCISSOR_TL: u32 = 0x28C4;
/// `PA_SC_WINDOW_SCISSOR_BR` (0x2082): right bits 0-14, bottom bits 16-30.
pub const DEV_PA_SC_WINDOW_SCISSOR_BR: u32 = 0x28C8;
/// `RB_COLOR_MASK` (0x2104): 4 bits per render target.
pub const DEV_RB_COLOR_MASK: u32 = 0x28DC;
/// `RB_STENCILREFMASK_BF` (0x210C) and `RB_STENCILREFMASK` (0x210D): reference bits 0-7, mask 8-15, write mask 16-23.
pub const DEV_RB_STENCILREFMASK_BF: u32 = 0x28FC;
pub const DEV_RB_STENCILREFMASK: u32 = 0x2900;
/// `PA_CL_VPORT_XSCALE, XOFFSET, YSCALE, YOFFSET, ZSCALE, ZOFFSET` (0x210F..0x2114), 6 floats.
pub const DEV_PA_CL_VPORT: u32 = 0x2908;
/// `RB_DEPTHCONTROL` (0x2200).
pub const DEV_RB_DEPTHCONTROL: u32 = 0x2934;
/// `RB_BLENDCONTROL0` (0x2201), the final value (blend disabled stores `0x00010001`).
pub const DEV_RB_BLENDCONTROL0: u32 = 0x2938;
/// `RB_COLORCONTROL` (0x2202).
pub const DEV_RB_COLORCONTROL: u32 = 0x293C;
/// `PA_SU_SC_MODE_CNTL` (0x2205).
pub const DEV_PA_SU_SC_MODE_CNTL: u32 = 0x2948;
/// `PA_CL_VTE_CNTL` (0x2206).
pub const DEV_PA_CL_VTE_CNTL: u32 = 0x294C;
/// `SetViewport` arguments as stored: x, y, width, height (clamped to the target), minz, maxz (floats).
pub const DEV_VIEWPORT_ARGS: u32 = 0x32E0;
/// The viewport rectangle in ints (x, y, width, height), input of the scissor computation.
pub const DEV_VIEWPORT_RECT: u32 = 0x32FC;
/// Non-zero when `SetScissorRect` is active (the scissor then intersects the viewport).
pub const DEV_SCISSOR_ENABLE: u32 = 0x3000;

// Read-only globals of D3D's data section used by `SetViewport` and the default viewport of a render target.
/// Default viewport applied by the internal `SetRenderTarget` (via 0x980248B8 and 0x98024818): ints x, y,
/// width, height, floats minz, maxz; `SetViewport` clamps it to the size of the target.
pub const DEFAULT_VIEWPORT: u32 = 0x9800_2AA0;
/// The 4 ints copied to `dev+0x32FC` by that same function (default scissor rectangle).
pub const DEFAULT_RECT: u32 = 0x9800_2AB8;
/// The float 0.5 `SetViewport` multiplies width and height by to get the `PA_CL_VPORT_*SCALE` values.
pub const HALF: u32 = 0x9800_2204;
