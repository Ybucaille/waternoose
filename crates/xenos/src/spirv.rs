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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every helper the emitter may add has to pass naga, which lacks some of GLSL's built-in functions.
    #[test]
    fn helpers_compile() {
        for (name, body) in crate::glsl::HELPERS {
            let deps: String = crate::glsl::HELPERS.iter().filter(|(n, _)| n != name && body.contains(&format!("{n}("))).map(|(_, b)| format!("{b}\n")).collect();
            let src = format!("#version 450\n{deps}{body}\nlayout(location = 0) out vec4 o;\nvoid main() {{ o = vec4(1.0); }}\n");
            if let Err(e) = glsl_to_spirv(&src, crate::ShaderKind::Pixel) {
                panic!("{name}: {e:?}");
            }
        }
    }

    /// The 7e3 encoding of `texfix` (its float bits path) against values worked out by hand.
    #[test]
    fn float_bits_encoding() {
        let code = |x: f32| ((x.to_bits() + 0x8000) >> 16) - 15872;
        assert_eq!((code(0.25), code(0.5), code(1.0), code(1.5), code(31.875)), (0x80, 0x100, 0x180, 0x1C0, 0x3FF));
        assert!(crate::glsl::HELPERS.iter().any(|(_, b)| b.contains("floatBitsToUint(x) + 0x8000u) >> 16) - 15872u")));
    }
}
