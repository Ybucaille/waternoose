//! Hand-encoded words: branches, operand typing, VMX128 and the properties of the
//! decoder over arbitrary words. Synthetic encodings only.

use ppc::{decode, Opcode, Operand};

const ADDR: u32 = 0x8200_0000;

fn text(w: u32) -> String {
    decode(w, ADDR).to_string()
}

/// VX128 operand packing (vd/va/vb are 7-bit register numbers).
fn vx128(base: u32, vd: u32, va: u32, vb: u32) -> u32 {
    base | (vd & 31) << 21 | (vd >> 5) << 2 | (va & 31) << 16 | ((va >> 5) & 1) << 5 | (va >> 6) << 10 | (vb & 31) << 11 | (vb >> 5)
}

#[test]
fn branches() {
    let cases: &[(u32, &str)] = &[
        (0x4800_0008, "b 0x82000008"),
        (0x4800_0009, "bl 0x82000008"),
        (0x4bff_fff0, "b 0x81fffff0"),
        (0x4800_0102, "ba 0x00000100"),
        (0x4800_0103, "bla 0x00000100"),
        (0x4182_0010, "beq 0x82000010"),
        (0x408a_0010, "bne cr2, 0x82000010"),
        (0x4198_fff0, "blt cr6, 0x81fffff0"),
        (0x4200_fff8, "bdnz 0x81fffff8"),
        (0x4240_0008, "bdz 0x82000008"),
        (0x40e2_0008, "bne+ 0x82000008"),
        (0x40c2_0008, "bne- 0x82000008"),
        (0x4182_0011, "beql 0x82000010"),
        (0x4180_0008, "blt 0x82000008"),
        (0x4081_0008, "ble 0x82000008"),
        (0x4280_0008, "bc 20, 0, 0x82000008"),
        (0x4e80_0020, "blr"),
        (0x4e80_0021, "blrl"),
        (0x4e80_0420, "bctr"),
        (0x4e80_0421, "bctrl"),
        (0x4d82_0020, "beqlr"),
        (0x4c9a_0020, "bnelr cr6"),
        (0x4d82_0420, "beqctr"),
        (0x4c00_0000, "mcrf cr0, cr0"),
    ];
    for &(w, want) in cases {
        assert_eq!(text(w), want, "word {w:#010x}");
    }
}

#[test]
fn branch_flags_and_targets() {
    let i = decode(0x4800_0001, 0x8200_1000);
    assert_eq!((i.op, i.lk, i.aa), (Opcode::B, true, false));
    assert_eq!(i.operands(), &[Operand::Target(0x8200_1000)]);
    let i = decode(0x4800_0003, 0x8200_1000);
    assert_eq!((i.lk, i.aa), (true, true));
    assert_eq!(i.operands(), &[Operand::Target(0)]);
    // backward conditional branch: displacement is sign-extended
    let i = decode(0x4182_fff0, 0x8200_1000);
    assert_eq!(i.operands(), &[Operand::Uimm(12), Operand::Uimm(2), Operand::Target(0x8200_0ff0)]);
}

#[test]
fn flags_and_typed_operands() {
    let i = decode(0x7c64_2e15, ADDR); // addo. r3,r4,r5
    assert_eq!((i.op, i.rc, i.oe), (Opcode::Add, true, true));
    assert_eq!(i.operands(), &[Operand::Gpr(3), Operand::Gpr(4), Operand::Gpr(5)]);
    assert_eq!(i.to_string(), "addo. r3, r4, r5");
    let i = decode(0x3860_8000, ADDR); // li r3,-32768
    assert_eq!(i.operands()[2], Operand::Simm(-32768));
    let i = decode(0x9421_ffc0, ADDR); // stwu r1,-64(r1)
    assert_eq!(i.operands()[1], Operand::Mem { base: 1, disp: -64, ra0: false });
    let i = decode(0xe864_fffc, ADDR); // lwa-like DS form with negative displacement: ld r3,-4(r4)
    assert_eq!(i.op, Opcode::Ld);
    assert_eq!(i.operands()[1], Operand::Mem { base: 4, disp: -4, ra0: true });
    assert!(decode(0x7c64_292d, ADDR).rc, "stwcx. always records");
    assert!(decode(0x3464_0008, ADDR).rc, "addic. always records");
    let i = decode(0xfc22_182a, ADDR);
    assert_eq!(i.operands(), &[Operand::Fpr(1), Operand::Fpr(2), Operand::Fpr(3)]);
}

#[test]
fn invalid_words() {
    for w in [0u32, 0x0400_0000, 0x2400_0000, 0x5800_0000, 0xe000_0000, 0xf400_0000, 0x1000_0001, 0x4c00_0002] {
        let i = decode(w, ADDR);
        assert!(!i.is_valid(), "{w:#010x} decoded as {}", i.op.mnemonic());
        assert_eq!(i.to_string(), format!(".long {w:#010x}"));
        assert!(i.operands().is_empty());
    }
}

#[test]
fn vector_loads_stores_left_right() {
    let cases: &[(u32, &str)] = &[
        (0x7c24_2c0e, "lvlx v1, r4, r5"),
        (0x7c24_2c4e, "lvrx v1, r4, r5"),
        (0x7c24_2d0e, "stvlx v1, r4, r5"),
        (0x7c24_2d4e, "stvrx v1, r4, r5"),
        (0x7c24_2e0e, "lvlxl v1, r4, r5"),
        (0x7c24_2f4e, "stvrxl v1, r4, r5"),
    ];
    for &(w, want) in cases {
        assert_eq!(text(w), want, "word {w:#010x}");
    }
}

#[test]
fn vmx128_three_operand_and_register_packing() {
    assert_eq!(text(vx128(0x1400_0010, 1, 2, 3)), "vaddfp128 v1, v2, v3");
    assert_eq!(text(0x149f_143e), "vaddfp128 v100, v127, v66");
    assert_eq!(text(vx128(0x1400_0090, 127, 127, 127)), "vmulfp128 v127, v127, v127");
    assert_eq!(text(vx128(0x1400_0190, 4, 5, 6)), "vmsum3fp128 v4, v5, v6");
    assert_eq!(text(vx128(0x1400_01d0, 4, 5, 6)), "vmsum4fp128 v4, v5, v6");
    assert_eq!(text(vx128(0x1400_00d0, 64, 33, 96)), "vmaddfp128 v64, v33, v96");
    assert_eq!(text(vx128(0x1400_0210, 1, 2, 3)), "vand128 v1, v2, v3");
    assert_eq!(text(vx128(0x1400_0350, 1, 2, 3)), "vsel128 v1, v2, v3");
    assert_eq!(text(vx128(0x1800_0300, 10, 70, 80)), "vmrghw128 v10, v70, v80");
    assert_eq!(text(vx128(0x1800_0380, 10, 0, 80)), "vupkhsb128 v10, v80");
    assert_eq!(text(vx128(0x1800_0050, 1, 2, 3)), "vrlw128 v1, v2, v3");
    assert_eq!(text(vx128(0x1400_0300, 1, 2, 3)), "vpkuhum128 v1, v2, v3");
}

#[test]
fn vmx128_special_forms() {
    // vperm128: the third source is a 3-bit field at bits 6..8
    assert_eq!(text(vx128(0x1400_0000, 1, 2, 3) | 5 << 6), "vperm128 v1, v2, v3, v5");
    assert_eq!(text(vx128(0x1000_0010, 1, 2, 3) | 9 << 6), "vsldoi128 v1, v2, v3, 9");
    // vpermwi128: 8-bit permute immediate split around the register fields
    let w = vx128(0x1800_0210, 5, 0, 70) | 0x1f << 16 | 0x7 << 6;
    assert_eq!(text(w), "vpermwi128 v5, v70, 255");
    let w = vx128(0x1800_0210, 5, 0, 70) | 0x0a << 16;
    assert_eq!(text(w), "vpermwi128 v5, v70, 10");
    // vrlimi128 / vpkd3d128: imm5 and z2
    let w = vx128(0x1800_0710, 3, 0, 4) | 0x0f << 16 | 2 << 6;
    assert_eq!(text(w), "vrlimi128 v3, v4, 15, 2");
    let w = vx128(0x1800_0610, 3, 0, 4) | 0x11 << 16 | 1 << 6;
    assert_eq!(text(w), "vpkd3d128 v3, v4, 17, 1");
    assert_eq!(text(vx128(0x1800_07f0, 3, 0, 4) | 2 << 16), "vupkd3d128 v3, v4, 2");
    assert_eq!(text(vx128(0x1800_0230, 3, 0, 4) | 2 << 16), "vcfpsxws128 v3, v4, 2");
    assert_eq!(text(vx128(0x1800_0730, 3, 0, 4) | 3 << 16), "vspltw128 v3, v4, 3");
    assert_eq!(text(vx128(0x1800_0770, 3, 0, 4) | 0x1f << 16), "vspltisw128 v3, -1");
    assert_eq!(text(vx128(0x1800_0630, 3, 0, 4)), "vrefp128 v3, v4");
    assert_eq!(text(vx128(0x1800_0330, 3, 0, 4)), "vrfim128 v3, v4");
    assert_eq!(text(vx128(0x1800_0670, 100, 0, 4)), "vrsqrtefp128 v100, v4");
    // compares: Rc is bit 6
    assert_eq!(text(vx128(0x1800_0000, 1, 2, 3)), "vcmpeqfp128 v1, v2, v3");
    assert_eq!(text(vx128(0x1800_0000, 1, 2, 3) | 1 << 6), "vcmpeqfp128. v1, v2, v3");
    assert_eq!(text(vx128(0x1800_0200, 1, 2, 3) | 1 << 6), "vcmpequw128. v1, v2, v3");
    assert_eq!(text(vx128(0x1800_0180, 1, 2, 3)), "vcmpbfp128 v1, v2, v3");
}

#[test]
fn vmx128_memory() {
    let m = |base: u32, vd: u32| base | (vd & 31) << 21 | (vd >> 5) << 2 | 4 << 16 | 5 << 11;
    assert_eq!(text(m(0x1000_00c3, 1)), "lvx128 v1, r4, r5");
    assert_eq!(text(m(0x1000_00c3, 127)), "lvx128 v127, r4, r5");
    assert_eq!(text(m(0x1000_01c3, 64)), "stvx128 v64, r4, r5");
    assert_eq!(text(m(0x1000_0003, 2)), "lvsl128 v2, r4, r5");
    assert_eq!(text(m(0x1000_0043, 2)), "lvsr128 v2, r4, r5");
    assert_eq!(text(m(0x1000_0083, 2)), "lvewx128 v2, r4, r5");
    assert_eq!(text(m(0x1000_0403, 90)), "lvlx128 v90, r4, r5");
    assert_eq!(text(m(0x1000_0443, 90)), "lvrx128 v90, r4, r5");
    assert_eq!(text(m(0x1000_0503, 90)), "stvlx128 v90, r4, r5");
    assert_eq!(text(m(0x1000_0543, 90)), "stvrx128 v90, r4, r5");
    assert_eq!(text(m(0x1000_0643, 90)), "lvrxl128 v90, r4, r5");
    assert_eq!(text(m(0x1000_03c3, 90)), "stvxl128 v90, r4, r5");
    let i = decode(m(0x1000_00c3, 100), ADDR);
    assert_eq!(i.operands()[0], Operand::Vr(100));
    assert_eq!(i.operands()[1], Operand::Gpr0(4));
}

fn xorshift(s: &mut u64) -> u32 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    (*s >> 16) as u32
}

#[test]
fn every_primary_opcode_space_decodes_without_panic() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for primary in 0..64u32 {
        let mut valid = 0u32;
        for _ in 0..20_000 {
            let w = (primary << 26) | (xorshift(&mut seed) & 0x03ff_ffff);
            let i = decode(w, ADDR);
            assert_eq!(i.word, w);
            assert_eq!(i.primary(), primary);
            let s = i.to_string();
            assert!(!s.is_empty());
            if i.is_valid() {
                valid += 1;
                assert!(!i.op.mnemonic().is_empty());
                assert!(s.starts_with(|c: char| c.is_ascii_lowercase()), "{w:#010x}: {s}");
            } else {
                assert!(s.starts_with(".long"));
            }
            assert_eq!(decode(w, ADDR), i, "decode is deterministic");
        }
        // Primary opcodes without any instruction on the Xenon.
        let empty = matches!(primary, 0 | 1 | 9 | 22 | 56 | 57 | 60 | 61);
        assert_eq!(valid == 0, empty, "primary {primary}: {valid} valid words");
    }
}

#[test]
fn vmx128_spaces_5_and_6_decode_some() {
    let mut seed = 42u64;
    for primary in [4u32, 5, 6] {
        let n = (0..20_000)
            .filter(|_| decode((primary << 26) | (xorshift(&mut seed) & 0x03ff_ffff), ADDR).is_valid())
            .count();
        assert!(n > 0, "primary {primary}");
    }
}

#[test]
fn opcode_table_is_consistent() {
    let mut seen = std::collections::HashSet::new();
    for &op in Opcode::ALL {
        assert!(seen.insert(op));
        assert!(!op.mnemonic().is_empty());
    }
    assert_eq!(Opcode::ALL.len(), 455);
}
