//! GLSL 450 to SPIR-V through `naga` (GLSL front end, SPIR-V back end).

use crate::{err, Result, ShaderKind};

/// Compiles the GLSL source of one shader to SPIR-V words (entry point `main`),
/// after validating it with `naga`.
pub fn glsl_to_spirv(glsl: &str, kind: ShaderKind) -> Result<Vec<u32>> {
    use naga::back::spv;
    use naga::front::glsl::{Frontend, Options};
    use naga::valid::{Capabilities, ValidationFlags, Validator};
    use naga::ShaderStage;

    let stage = match kind {
        ShaderKind::Vertex => ShaderStage::Vertex,
        ShaderKind::Pixel => ShaderStage::Fragment,
    };
    let module = match Frontend::default().parse(&Options::from(stage), glsl) {
        Ok(m) => m,
        Err(e) => return err(format!("naga GLSL front end: {e:?}")),
    };
    let info = match Validator::new(ValidationFlags::all(), Capabilities::all()).validate(&module) {
        Ok(i) => i,
        Err(e) => return err(format!("naga validation: {e:?}")),
    };
    let options = spv::Options { lang_version: (1, 3), ..spv::Options::default() };
    let pipeline = spv::PipelineOptions { shader_stage: stage, entry_point: "main".into() };
    match spv::write_vec(&module, &info, &options, Some(&pipeline)) {
        Ok(w) => Ok(w),
        Err(e) => err(format!("naga SPIR-V back end: {e:?}")),
    }
}

/// The SPIR-V words as little-endian bytes (the `.spv` file format).
pub fn spirv_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}
