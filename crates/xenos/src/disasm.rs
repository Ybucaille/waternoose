//! Text disassembly of decoded microcode, in the style of the XNA / Xenia
//! disassemblers, with constants annotated by their constant table names.

use crate::ctab::{Ctab, RegisterSet};
use crate::ucode::*;
use std::collections::BTreeSet;
use std::fmt::Write;

fn pred_prefix(predicated: bool, condition: bool) -> &'static str {
    match (predicated, condition) {
        (false, _) => "",
        (true, true) => "(p0) ",
        (true, false) => "(!p0) ",
    }
}

fn index_text(index: u32, mode: IndexMode, abs: bool) -> String {
    match mode {
        IndexMode::Absolute if abs => format!("[{index}]"),
        IndexMode::Absolute => index.to_string(),
        IndexMode::A0 => format!("[{index}+a0]"),
        IndexMode::Loop => format!("[{index}+aL]"),
    }
}

fn operand_text(o: &Operand, ctab: Option<&Ctab>) -> String {
    let mut s = String::new();
    if o.negate {
        s.push('-');
    }
    s.push(if o.file == SrcFile::Register { 'r' } else { 'c' });
    if o.abs {
        s.push_str("_abs");
    }
    s.push_str(&index_text(o.index, o.mode, o.abs));
    if !o.is_standard_swizzle() {
        s.push('.');
        s.extend(o.comps[..o.count as usize].iter().map(|c| c.ch()));
    }
    if o.file == SrcFile::Constant && o.mode == IndexMode::Absolute {
        if let Some(n) = ctab.and_then(|t| t.name_of(RegisterSet::Float4, o.index)) {
            let _ = write!(s, " /* {n} */");
        }
    }
    s
}

fn result_text(target: Target, index: u32, mode: IndexMode, mask: u8, comps: [Sw; 4]) -> String {
    let mut s = String::new();
    let indexed = match target {
        Target::Register => {
            s.push('r');
            true
        }
        Target::Interpolator => {
            s.push('o');
            true
        }
        Target::Position => {
            s.push_str("oPos");
            false
        }
        Target::PointSize => {
            s.push_str("oPts");
            false
        }
        Target::ExportAddress => {
            s.push_str("eA");
            false
        }
        Target::ExportData => {
            s.push_str("eM");
            true
        }
        Target::Color => {
            s.push_str("oC");
            true
        }
        Target::Depth => {
            s.push_str("oDepth");
            false
        }
    };
    if indexed {
        s.push_str(&index_text(index, mode, false));
    }
    if mask == 0 {
        s.push_str("._");
    } else if mask != 0xf || comps != Sw::XYZW {
        s.push('.');
        for (k, c) in comps.iter().enumerate() {
            s.push(if mask >> k & 1 != 0 { c.ch() } else { '_' });
        }
    }
    s
}

fn alu_result_text(r: &AluResult) -> String {
    result_text(r.target, r.index, r.mode, r.mask, r.comps)
}

fn fetch_result_text(dest: u32, rel: bool, swz: &[FetchDest; 4]) -> String {
    let mut mask = 0u8;
    let mut comps = Sw::XYZW;
    for (k, d) in swz.iter().enumerate() {
        if let FetchDest::Comp(c) = d {
            mask |= 1 << k;
            comps[k] = *c;
        }
    }
    result_text(Target::Register, dest, if rel { IndexMode::Loop } else { IndexMode::Absolute }, mask, comps)
}

fn fetch_src_text(src: u32, rel: bool, comps: &[Sw]) -> String {
    let mut s = format!("r{}", index_text(src, if rel { IndexMode::Loop } else { IndexMode::Absolute }, false));
    s.push('.');
    s.extend(comps.iter().map(|c| c.ch()));
    s
}

/// The text of one ALU instruction: one line, or two when both halves do something.
pub fn alu_lines(a: &Alu, kind: crate::ShaderKind, ctab: Option<&Ctab>) -> Vec<String> {
    let pred = pred_prefix(a.predicated, a.pred_condition);
    let (vnop, snop) = (a.vector_is_default_nop(kind), a.scalar_is_default_nop(kind));
    if vnop && snop {
        return vec![format!("{pred}nop")];
    }
    let mut lines = Vec::new();
    if !vnop {
        let mut s = format!("{pred}{}", a.vector_op.name());
        let r = a.vector_result(kind).expect("validated at decode");
        if r.clamp {
            s.push_str("_sat");
        }
        let _ = write!(s, " {}", alu_result_text(&r));
        for o in a.vector_operands() {
            let _ = write!(s, ", {}", operand_text(&o, ctab));
        }
        lines.push(s);
    }
    if !snop {
        let mut s = format!("{}{pred}{}", if vnop { "" } else { "+ " }, a.scalar_op.name());
        let r = a.scalar_result(kind).expect("validated at decode");
        if r.clamp {
            s.push_str("_sat");
        }
        let _ = write!(s, " {}", alu_result_text(&r));
        for o in a.scalar_operands() {
            let _ = write!(s, ", {}", operand_text(&o, ctab));
        }
        lines.push(s);
    }
    lines
}

/// The text of a vertex fetch.
pub fn vertex_fetch_text(v: &VertexFetch) -> String {
    let mut s = String::new();
    s.push_str(pred_prefix(v.predicated, v.pred_condition));
    s.push_str(if v.is_mini { "vfetch_mini " } else { "vfetch_full " });
    s.push_str(&fetch_result_text(v.dest, v.dest_rel, &v.dest_swizzle));
    if !v.is_mini {
        let _ = write!(s, ", {}, vf{}", fetch_src_text(v.src, v.src_rel, &[v.src_comp]), v.fetch_constant);
        if v.index_rounded {
            s.push_str(", RoundIndex=true");
        }
    }
    if v.exp_adjust != 0 {
        let _ = write!(s, ", ExpAdjust={}", v.exp_adjust);
    }
    if v.offset != 0 {
        let _ = write!(s, ", Offset={}", v.offset);
    }
    if let Some(n) = v.format.name() {
        let _ = write!(s, ", DataFormat={n}");
    }
    if !v.is_mini && v.stride != 0 {
        let _ = write!(s, ", Stride={}", v.stride);
    }
    if v.signed {
        s.push_str(", Signed=true");
    }
    if v.integer {
        s.push_str(", NumFormat=integer");
    }
    if v.prefetch_count != 0 {
        let _ = write!(s, ", PrefetchCount={}", v.prefetch_count + 1);
    }
    s
}

/// The text of a texture fetch.
pub fn texture_fetch_text(t: &TextureFetch, ctab: Option<&Ctab>) -> String {
    let dim = ["1D", "2D", "3D", "Cube"][t.dimension as usize];
    let name = match t.op {
        TexOp::Fetch => format!("tfetch{dim}"),
        TexOp::BorderColorFrac => format!("getBCF{dim}"),
        TexOp::ComputedLod => format!("getCompTexLOD{dim}"),
        TexOp::Gradients => "getGradients".into(),
        TexOp::Weights => format!("getWeights{dim}"),
        TexOp::SetLod => "setTexLOD".into(),
        TexOp::SetGradientsH => "setGradientH".into(),
        TexOp::SetGradientsV => "setGradientV".into(),
    };
    let mut s = format!("{}{name} ", pred_prefix(t.predicated, t.pred_condition));
    if t.op.has_dest() {
        let _ = write!(s, "{}, ", fetch_result_text(t.dest, t.dest_rel, &t.dest_swizzle));
    }
    s.push_str(&fetch_src_text(t.src, t.src_rel, &t.src_swizzle[..t.src_components() as usize]));
    if t.op.has_dest() {
        let _ = write!(s, ", tf{}", t.fetch_constant);
        if let Some(n) = ctab.and_then(|c| c.name_of(RegisterSet::Sampler, t.fetch_constant)) {
            let _ = write!(s, " /* {n} */");
        }
        if !t.fetch_valid_only {
            s.push_str(", FetchValidOnly=false");
        }
        if t.unnormalized {
            s.push_str(", UnnormalizedTextureCoords=true");
        }
        for (label, f) in [("MagFilter", t.mag), ("MinFilter", t.min), ("MipFilter", t.mip), ("VolMagFilter", t.vol_mag), ("VolMinFilter", t.vol_min)] {
            if f != Filter::UseFetchConst {
                let _ = write!(s, ", {label}={}", f.name());
            }
        }
        if t.aniso != Aniso::UseFetchConst {
            let _ = write!(s, ", AnisoFilter={}", t.aniso.name());
        }
        if !t.use_computed_lod {
            s.push_str(", UseComputedLOD=false");
        }
        if t.use_register_lod {
            s.push_str(", UseRegisterLOD=true");
        }
        if t.use_register_gradients {
            s.push_str(", UseRegisterGradients=true");
        }
        if t.lod_bias != 0.0 {
            let _ = write!(s, ", LODBias={}", t.lod_bias);
        }
        for (k, label) in ["OffsetX", "OffsetY", "OffsetZ"].iter().enumerate() {
            if t.offset[k] != 0.0 && k < t.dimension.components() as usize {
                let _ = write!(s, ", {label}={}", t.offset[k]);
            }
        }
    }
    s
}

fn cf_cond_text(cond: JumpCond) -> (String, String) {
    // (prefix, bool operand)
    match cond {
        JumpCond::Always => (String::new(), String::new()),
        JumpCond::Predicate { condition } => (pred_prefix(true, condition).into(), String::new()),
        JumpCond::Bool { index, condition } => (String::new(), format!("{}b{index}", if condition { "" } else { "!" })),
    }
}

fn cf_text(c: &Cf, kind: crate::ShaderKind, ctab: Option<&Ctab>) -> String {
    let bool_note = |index: u32, ctab: Option<&Ctab>| {
        ctab.and_then(|t| t.name_of(RegisterSet::Bool, index)).map(|n| format!(" /* {n} */")).unwrap_or_default()
    };
    match c.op {
        CfOp::Nop => "cnop".into(),
        CfOp::Exec(e) => {
            let name = if e.end { "exece" } else { "exec" };
            let mut s = match e.cond {
                ExecCond::Always => name.to_string(),
                ExecCond::Predicate { condition } => format!("{}{name}", pred_prefix(true, condition)),
                ExecCond::Bool { index, condition } => {
                    format!("c{name} {}b{index}{}", if condition { "" } else { "!" }, bool_note(index, ctab))
                }
            };
            if e.yield_ {
                s.push_str(if matches!(e.cond, ExecCond::Bool { .. }) { ", Yield=true" } else { " Yield=true" });
            }
            if !e.predicate_clean {
                s.push_str("    // PredicateClean=false");
            }
            s
        }
        CfOp::LoopStart { address, repeat, loop_id } => {
            format!("loop i{loop_id}, L{address}{}", if repeat { ", Repeat=true" } else { "" })
        }
        CfOp::LoopEnd { address, loop_id, predicated_break, condition } => {
            format!("{}endloop i{loop_id}, L{address}", pred_prefix(predicated_break, condition))
        }
        CfOp::Call { address, cond } | CfOp::Jump { address, cond } => {
            let is_call = matches!(c.op, CfOp::Call { .. });
            let (pre, b) = cf_cond_text(cond);
            let (call, jmp) = (("call", "ccall"), ("jmp", "cjmp"));
            let (plain, cond_name) = if is_call { call } else { jmp };
            match cond {
                JumpCond::Bool { index, .. } => format!("{cond_name} {b}{}, L{address}", bool_note(index, ctab)),
                _ => format!("{pre}{plain} L{address}"),
            }
        }
        CfOp::Return => "ret".into(),
        CfOp::Alloc { kind: k, size } => match k {
            AllocKind::None => "alloc".into(),
            AllocKind::Position => "alloc position".into(),
            AllocKind::Interpolators => {
                format!("alloc {}", if kind == crate::ShaderKind::Vertex { "interpolators" } else { "colors" })
            }
            AllocKind::Memory => format!("alloc export = {size}"),
        },
        CfOp::MarkVsFetchDone => "mark_vs_fetch_done".into(),
    }
}

/// Disassembles a whole program. `ctab` supplies the names that annotate
/// constants, boolean constants and samplers.
pub fn disassemble(p: &Program, ctab: Option<&Ctab>) -> String {
    let mut labels = BTreeSet::new();
    for c in &p.cf {
        match c.op {
            CfOp::Call { address, .. } | CfOp::Jump { address, .. } | CfOp::LoopStart { address, .. } | CfOp::LoopEnd { address, .. } => {
                labels.insert(address);
            }
            _ => {}
        }
    }
    let mut out = String::new();
    for (i, c) in p.cf.iter().enumerate() {
        if labels.contains(&(i as u32)) {
            let _ = writeln!(out, "                  label L{i}");
        }
        let _ = writeln!(out, "/* {:4}.{} */ {}", i / 2, i % 2, cf_text(c, p.kind, ctab));
        let CfOp::Exec(e) = c.op else { continue };
        for k in 0..e.count {
            let a = (e.address + k) as usize;
            let lines = match p.instrs[a].as_ref().expect("decoded by Program::decode") {
                Instr::Alu(x) => alu_lines(x, p.kind, ctab),
                Instr::VertexFetch(v) => vec![vertex_fetch_text(v)],
                Instr::TextureFetch(t) => vec![texture_fetch_text(t, ctab)],
            };
            for (n, l) in lines.iter().enumerate() {
                if n == 0 {
                    let _ = writeln!(out, "/* {a:4}   */     {l}");
                } else {
                    let _ = writeln!(out, "/*        */     {l}");
                }
            }
        }
    }
    let un = p.unreferenced();
    if !un.is_empty() {
        let _ = writeln!(out, "/* unreferenced instruction slots: {un:?} */");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShaderKind;

    fn alu(w: [u32; 3], kind: ShaderKind) -> Vec<String> {
        // Wrap in a one-instruction program: exece addr 1 count 1.
        let words = [0x0000_1001, 0x0000_2200, 0, w[0], w[1], w[2]];
        let p = Program::decode(&words, kind).unwrap();
        let Some(Instr::Alu(a)) = p.instrs[1] else { panic!() };
        alu_lines(&a, kind, None)
    }

    #[test]
    fn export_position_move() {
        // A dp4 into oPos.x, the scalar half is a nop (retain_prev).
        let l = alu([0xc801_803e, 0x00a7_a700, 0xaf01_0000], ShaderKind::Vertex);
        assert_eq!(l, vec!["dp4 oPos.x___, r1.wzxy, c0.wzxy".to_string()]);
    }

    #[test]
    fn default_nop() {
        // max r0._, r0, r0 + retain_prev r0._ : vector op 2, scalar op 50, src regs r0 (temp).
        let w0 = 50 << 26;
        let w2 = (2 << 24) | (1 << 31) | (1 << 30);
        // src1/src2 swizzle xyzw standard = 0b11_10_01_00 per the +component rule: 0x00 means identity.
        assert_eq!(alu([w0, 0, w2], ShaderKind::Pixel), vec!["nop".to_string()]);
    }

    #[test]
    fn constant_annotation_and_scalar_half() {
        use crate::ctab::{Constant, TypeInfo};
        let ctab = Ctab {
            creator: String::new(),
            version: 0,
            flags: 0,
            target: "vs_3_0".into(),
            constants: vec![Constant {
                name: "WorldViewProj".into(),
                set: RegisterSet::Float4,
                index: 4,
                count: 4,
                ty: TypeInfo { class: 3, ty: 3, rows: 4, columns: 4, elements: 1, struct_members: 0 },
                default_offset: 0,
            }],
        };
        // dp4 r1.x___ ... build: vector op 15 (dp4) dest r1 mask x, src1 = r0, src2 = c5 (const), scalar retain_prev.
        let w0 = (50u32 << 26) | 1 << 16 | 1;
        let w1 = 0;
        let w2 = (15u32 << 24) | 5 << 8 | 1 << 31; // src1 temp r0, src2 const reg 5, src3 const
        let words = [0x0000_1001, 0x0000_2200, 0, w0, w1, w2];
        let p = Program::decode(&words, ShaderKind::Vertex).unwrap();
        let text = disassemble(&p, Some(&ctab));
        assert!(text.contains("dp4 r1.x___, r0, c5 /* WorldViewProj[1] */"), "{text}");
        assert!(text.contains("exece"), "{text}");
    }

    #[test]
    fn fetch_text() {
        // tfetch2D r1, r0.xy, tf0: opcode 1, dst r1, src r0, dimension 2D, dest swizzle xyzw.
        let w0 = 1 | 1 << 12;
        let w1 = 0b011_010_001_000 | 1 << 28; // swizzle x,y,z,w; UseComputedLOD
        let w2 = 1 << 14;
        let words = [0x0001_1001, 0x0000_2200, 0, w0, w1, w2];
        let p = Program::decode(&words, ShaderKind::Pixel).unwrap();
        let text = disassemble(&p, None);
        assert!(text.contains("tfetch2D r1, r0.xx, tf0, FetchValidOnly=false"), "{text}");
    }
}
