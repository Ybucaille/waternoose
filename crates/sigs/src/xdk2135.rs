//! Direct3D of the XDK 2135 (launch era, linked in Geometry Wars Retro Evolved): none of its code is that of the
//! 17559 reference, so its entry points are kept as digests of their masked bodies, `(name, words, digest)` as
//! [`crate::digest`] computes them. No code of the title is stored.
//!
//! Identified in Geometry Wars' `default.xex` by evidence other than the digest: the render and sampler state tables
//! of the data section (same order and default values as the reference's), the kernel imports called (`VdSwap`,
//! `VdGlobalDevice`), the PM4 written, the device fields shared between functions and the arguments of the call
//! sites. The entries not listed were not found: most are not linked in that title (indexed draws, user-pointer
//! draws, predicated tiling, index buffers, thread ownership) and the shader constant setters are inlined.

pub const DIGESTS: &[(&str, u32, u64)] = &[
    ("D3DDevice_Release", 21, 0xad26575a1c5dfcf3),
    ("Direct3D_CreateDevice", 34, 0x441084514de3ca26),
    ("SetRenderState_CullMode", 13, 0x16c7966efbc4cff6),
    ("SetRenderState_AlphaTestEnable", 13, 0xda9c3c28f88b139e),
    ("SetRenderState_AlphaBlendEnable", 35, 0xdb27c7d23948fb57),
    ("SetRenderState_SrcBlend", 37, 0x19fad832723b78ac),
    ("SetRenderState_DestBlend", 37, 0x8e82046db560cbee),
    ("SetRenderState_AlphaRef", 27, 0xd1511c4b7e49a742),
    ("SetRenderState_AlphaFunc", 13, 0x99a17501db089c7a),
    ("SetRenderState_ZEnable", 33, 0x228a47c49ad20001),
    ("SetRenderState_ZWriteEnable", 13, 0x4d86e58542b26dbe),
    ("SetRenderState_ZFunc", 13, 0x15a844cc7ec2e128),
    ("SetRenderState_ColorWriteEnable", 15, 0x66d2586db3da07be),
    ("SetSamplerState_MinFilter", 33, 0x4f58296603db6691),
    ("SetSamplerState_MagFilter", 33, 0x8e8c63ef31622e6b),
    ("SetStreamSource", 40, 0xf58684f58db961e8),
    ("GetRenderTarget", 17, 0x6336954f5ac13fd6),
    ("SetDepthStencilSurface", 116, 0xc161c67564f98d67),
    ("BaseTexture_GetLevelCount", 4, 0xd1516277efda01e2),
    ("CreateTexture", 72, 0x0a39808780032f7f),
    ("CreateRenderTarget", 194, 0x3bdffbd907897a4b),
    ("SetTexture", 97, 0x53e5a8a858031a86),
    ("SetPixelShader", 82, 0xc8adbe66d80124d9),
    ("SetVertexShader", 26, 0x5edce944525a761c),
    ("SetVertexDeclaration", 31, 0xcd0cab824ee546c4),
    ("CreateVertexDeclaration", 47, 0xa673c306de5a8921),
    ("CreatePixelShader", 60, 0x7cd4ad04999903a0),
    ("CreateVertexShader", 54, 0x3c7ced42137824ee),
    ("Swap", 375, 0x6ab7d9f0482ddd68),
    ("Clear", 44, 0x8901328419ea2865),
    ("DrawVertices", 143, 0x079f5d9095ad44c8),
    ("Resolve", 865, 0x88e76d7c4d17f6a1),
    ("CreateVertexBuffer", 44, 0xe71ccecc34dab1cd),
    ("VertexBuffer_Unlock", 9, 0xf47490364cab15de),
    ("Resource_Release", 32, 0xa69c6e33ad378ea8),
    ("VertexBuffer_Lock", 27, 0x2f7d8e735189db78),
    ("SetRenderTarget_internal", 218, 0x5359221f1feb4d4f),
    ("BlockUntilFence", 57, 0x2cb6c386956272e0),
    ("BlockUntilIdle", 29, 0x94a93e60927b64ef),
];
