//! Runs the parser and decoder on the 17 shaders of the boot animation module.
//! Skipped when the XEX is not in the repository checkout (it is never committed).

use xenos::container::{find, parse};
use xenos::ucode::Program;
use xenos::ShaderKind;

const XEX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../dumps/extracted/17559/$flash_bootanim.xex");

/// Container addresses S0..S16 (`docs/bootanim.md`, "Frame anatomy").
const ADDRS: [u32; 17] = [
    0x9800_0690, 0x9800_07D8, 0x9800_08E0, 0x9800_0A08, 0x9800_0AD0, 0x9800_0D60, 0x9800_1018, 0x9800_1128, 0x9800_1248,
    0x9800_1528, 0x9800_1740, 0x9800_1C40, 0x9800_1EF0, 0x9800_2338, 0x9800_2418, 0x9800_2658, 0x9800_27A0,
];

#[test]
#[ignore = "needs the bootanim XEX"]
fn boot_animation_shaders() {
    let Ok(bytes) = std::fs::read(XEX) else {
        eprintln!("skipped: {XEX} not found");
        return;
    };
    let img = recomp::Image::from_xex(&bytes).unwrap();
    let found = find(&img.data, img.base);
    assert_eq!(found, ADDRS, "container addresses");
    let (mut vs, mut ps) = (0, 0);
    for (n, &addr) in found.iter().enumerate() {
        let c = parse(&img.data[(addr - img.base) as usize..]).unwrap_or_else(|e| panic!("S{n}: {e}"));
        match c.kind {
            ShaderKind::Vertex => vs += 1,
            ShaderKind::Pixel => ps += 1,
        }
        let end = addr + c.size();
        // Containers never overlap (they are padded to 8 bytes; other data sits after S12 and S14).
        if let Some(&next) = found.get(n + 1) {
            assert!(next >= end, "S{n}: size {:#x} overlaps the next container", c.size());
        }
        let p = Program::decode(&c.ucode, c.kind).unwrap_or_else(|e| panic!("S{n}: {e}"));
        assert!(p.instruction_count() > 0, "S{n}: empty program");
        let text = xenos::disasm::disassemble(&p, Some(&c.ctab));
        assert!(text.contains("exec"), "S{n}: no exec in the disassembly");
        for k in &c.ctab.constants {
            assert!(!k.name.is_empty(), "S{n}: unnamed constant");
        }
    }
    assert_eq!((vs, ps), (6, 11));
}
