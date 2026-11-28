// Opcode lookup, structured after the Xenia decoder tables (BSD-3-Clause, see THIRD_PARTY.md).
use crate::opcode::Opcode;
use crate::opcode::Opcode::*;

fn bits(w: u32, a: u32, b: u32) -> u32 {
    (w >> (31 - b)) & ((1u32 << (b - a + 1)) - 1)
}

pub(crate) fn lookup(w: u32) -> Opcode {
    match bits(w, 0, 5) {
        2 => Tdi,
        3 => Twi,
        4 => {
            if let Some(o) = match (bits(w, 21, 27) << 4) | bits(w, 30, 31) {
                0b00000000011 => Some(Lvsl128),
                0b00001000011 => Some(Lvsr128),
                0b00010000011 => Some(Lvewx128),
                0b00011000011 => Some(Lvx128),
                0b00110000011 => Some(Stvewx128),
                0b00111000011 => Some(Stvx128),
                0b01011000011 => Some(Lvxl128),
                0b01111000011 => Some(Stvxl128),
                0b10000000011 => Some(Lvlx128),
                0b10001000011 => Some(Lvrx128),
                0b10100000011 => Some(Stvlx128),
                0b10101000011 => Some(Stvrx128),
                0b11000000011 => Some(Lvlxl128),
                0b11001000011 => Some(Lvrxl128),
                0b11100000011 => Some(Stvlxl128),
                0b11101000011 => Some(Stvrxl128),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 21, 31) {
                0b00000000000 => Some(Vaddubm),
                0b00000000010 => Some(Vmaxub),
                0b00000000100 => Some(Vrlb),
                0b00000001000 => Some(Vmuloub),
                0b00000001010 => Some(Vaddfp),
                0b00000001100 => Some(Vmrghb),
                0b00000001110 => Some(Vpkuhum),
                0b00001000000 => Some(Vadduhm),
                0b00001000010 => Some(Vmaxuh),
                0b00001000100 => Some(Vrlh),
                0b00001001000 => Some(Vmulouh),
                0b00001001010 => Some(Vsubfp),
                0b00001001100 => Some(Vmrghh),
                0b00001001110 => Some(Vpkuwum),
                0b00010000000 => Some(Vadduwm),
                0b00010000010 => Some(Vmaxuw),
                0b00010000100 => Some(Vrlw),
                0b00010001100 => Some(Vmrghw),
                0b00010001110 => Some(Vpkuhus),
                0b00011001110 => Some(Vpkuwus),
                0b00100000010 => Some(Vmaxsb),
                0b00100000100 => Some(Vslb),
                0b00100001000 => Some(Vmulosb),
                0b00100001010 => Some(Vrefp),
                0b00100001100 => Some(Vmrglb),
                0b00100001110 => Some(Vpkshus),
                0b00101000010 => Some(Vmaxsh),
                0b00101000100 => Some(Vslh),
                0b00101001000 => Some(Vmulosh),
                0b00101001010 => Some(Vrsqrtefp),
                0b00101001100 => Some(Vmrglh),
                0b00101001110 => Some(Vpkswus),
                0b00110000000 => Some(Vaddcuw),
                0b00110000010 => Some(Vmaxsw),
                0b00110000100 => Some(Vslw),
                0b00110001010 => Some(Vexptefp),
                0b00110001100 => Some(Vmrglw),
                0b00110001110 => Some(Vpkshss),
                0b00111000100 => Some(Vsl),
                0b00111001010 => Some(Vlogefp),
                0b00111001110 => Some(Vpkswss),
                0b01000000000 => Some(Vaddubs),
                0b01000000010 => Some(Vminub),
                0b01000000100 => Some(Vsrb),
                0b01000001000 => Some(Vmuleub),
                0b01000001010 => Some(Vrfin),
                0b01000001100 => Some(Vspltb),
                0b01000001110 => Some(Vupkhsb),
                0b01001000000 => Some(Vadduhs),
                0b01001000010 => Some(Vminuh),
                0b01001000100 => Some(Vsrh),
                0b01001001000 => Some(Vmuleuh),
                0b01001001010 => Some(Vrfiz),
                0b01001001100 => Some(Vsplth),
                0b01001001110 => Some(Vupkhsh),
                0b01010000000 => Some(Vadduws),
                0b01010000010 => Some(Vminuw),
                0b01010000100 => Some(Vsrw),
                0b01010001010 => Some(Vrfip),
                0b01010001100 => Some(Vspltw),
                0b01010001110 => Some(Vupklsb),
                0b01011000100 => Some(Vsr),
                0b01011001010 => Some(Vrfim),
                0b01011001110 => Some(Vupklsh),
                0b01100000000 => Some(Vaddsbs),
                0b01100000010 => Some(Vminsb),
                0b01100000100 => Some(Vsrab),
                0b01100001000 => Some(Vmulesb),
                0b01100001010 => Some(Vcfux),
                0b01100001100 => Some(Vspltisb),
                0b01100001110 => Some(Vpkpx),
                0b01101000000 => Some(Vaddshs),
                0b01101000010 => Some(Vminsh),
                0b01101000100 => Some(Vsrah),
                0b01101001000 => Some(Vmulesh),
                0b01101001010 => Some(Vcfsx),
                0b01101001100 => Some(Vspltish),
                0b01101001110 => Some(Vupkhpx),
                0b01110000000 => Some(Vaddsws),
                0b01110000010 => Some(Vminsw),
                0b01110000100 => Some(Vsraw),
                0b01110001010 => Some(Vctuxs),
                0b01110001100 => Some(Vspltisw),
                0b01111001010 => Some(Vctsxs),
                0b01111001110 => Some(Vupklpx),
                0b10000000000 => Some(Vsububm),
                0b10000000010 => Some(Vavgub),
                0b10000000100 => Some(Vand),
                0b10000001010 => Some(Vmaxfp),
                0b10000001100 => Some(Vslo),
                0b10001000000 => Some(Vsubuhm),
                0b10001000010 => Some(Vavguh),
                0b10001000100 => Some(Vandc),
                0b10001001010 => Some(Vminfp),
                0b10001001100 => Some(Vsro),
                0b10010000000 => Some(Vsubuwm),
                0b10010000010 => Some(Vavguw),
                0b10010000100 => Some(Vor),
                0b10011000100 => Some(Vxor),
                0b10100000010 => Some(Vavgsb),
                0b10100000100 => Some(Vnor),
                0b10101000010 => Some(Vavgsh),
                0b10110000000 => Some(Vsubcuw),
                0b10110000010 => Some(Vavgsw),
                0b11000000000 => Some(Vsububs),
                0b11000000100 => Some(Mfvscr),
                0b11000001000 => Some(Vsum4ubs),
                0b11001000000 => Some(Vsubuhs),
                0b11001000100 => Some(Mtvscr),
                0b11001001000 => Some(Vsum4shs),
                0b11010000000 => Some(Vsubuws),
                0b11010001000 => Some(Vsum2sws),
                0b11100000000 => Some(Vsubsbs),
                0b11100001000 => Some(Vsum4sbs),
                0b11101000000 => Some(Vsubshs),
                0b11110000000 => Some(Vsubsws),
                0b11110001000 => Some(Vsumsws),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 22, 31) {
                0b0000000110 => Some(Vcmpequb),
                0b0001000110 => Some(Vcmpequh),
                0b0010000110 => Some(Vcmpequw),
                0b0011000110 => Some(Vcmpeqfp),
                0b0111000110 => Some(Vcmpgefp),
                0b1000000110 => Some(Vcmpgtub),
                0b1001000110 => Some(Vcmpgtuh),
                0b1010000110 => Some(Vcmpgtuw),
                0b1011000110 => Some(Vcmpgtfp),
                0b1100000110 => Some(Vcmpgtsb),
                0b1101000110 => Some(Vcmpgtsh),
                0b1110000110 => Some(Vcmpgtsw),
                0b1111000110 => Some(Vcmpbfp),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 26, 31) {
                0b100000 => Some(Vmhaddshs),
                0b100001 => Some(Vmhraddshs),
                0b100010 => Some(Vmladduhm),
                0b100100 => Some(Vmsumubm),
                0b100101 => Some(Vmsummbm),
                0b100110 => Some(Vmsumuhm),
                0b100111 => Some(Vmsumuhs),
                0b101000 => Some(Vmsumshm),
                0b101001 => Some(Vmsumshs),
                0b101010 => Some(Vsel),
                0b101011 => Some(Vperm),
                0b101100 => Some(Vsldoi),
                0b101110 => Some(Vmaddfp),
                0b101111 => Some(Vnmsubfp),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 27, 27) {
                0b1 => Some(Vsldoi128),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        5 => {
            if let Some(o) = match (bits(w, 22, 22) << 5) | bits(w, 27, 27) {
                0b000000 => Some(Vperm128),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match (bits(w, 22, 25) << 2) | bits(w, 27, 27) {
                0b000001 => Some(Vaddfp128),
                0b000101 => Some(Vsubfp128),
                0b001001 => Some(Vmulfp128),
                0b001101 => Some(Vmaddfp128),
                0b010001 => Some(Vmaddcfp128),
                0b010101 => Some(Vnmsubfp128),
                0b011001 => Some(Vmsum3fp128),
                0b011101 => Some(Vmsum4fp128),
                0b100000 => Some(Vpkshss128),
                0b100001 => Some(Vand128),
                0b100100 => Some(Vpkshus128),
                0b100101 => Some(Vandc128),
                0b101000 => Some(Vpkswss128),
                0b101001 => Some(Vnor128),
                0b101100 => Some(Vpkswus128),
                0b101101 => Some(Vor128),
                0b110000 => Some(Vpkuhum128),
                0b110001 => Some(Vxor128),
                0b110100 => Some(Vpkuhus128),
                0b110101 => Some(Vsel128),
                0b111000 => Some(Vpkuwum128),
                0b111001 => Some(Vslo128),
                0b111100 => Some(Vpkuwus128),
                0b111101 => Some(Vsro128),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        6 => {
            if let Some(o) = match (bits(w, 21, 22) << 5) | bits(w, 26, 27) {
                0b0100001 => Some(Vpermwi128),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match (bits(w, 21, 23) << 4) | bits(w, 26, 27) {
                0b1100001 => Some(Vpkd3d128),
                0b1110001 => Some(Vrlimi128),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 21, 27) {
                0b0100011 => Some(Vcfpsxws128),
                0b0100111 => Some(Vcfpuxws128),
                0b0101011 => Some(Vcsxwfp128),
                0b0101111 => Some(Vcuxwfp128),
                0b0110011 => Some(Vrfim128),
                0b0110111 => Some(Vrfin128),
                0b0111011 => Some(Vrfip128),
                0b0111111 => Some(Vrfiz128),
                0b1100011 => Some(Vrefp128),
                0b1100111 => Some(Vrsqrtefp128),
                0b1101011 => Some(Vexptefp128),
                0b1101111 => Some(Vlogefp128),
                0b1110011 => Some(Vspltw128),
                0b1110111 => Some(Vspltisw128),
                0b1111111 => Some(Vupkd3d128),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match (bits(w, 22, 24) << 3) | bits(w, 27, 27) {
                0b000000 => Some(Vcmpeqfp128),
                0b001000 => Some(Vcmpgefp128),
                0b010000 => Some(Vcmpgtfp128),
                0b011000 => Some(Vcmpbfp128),
                0b100000 => Some(Vcmpequw128),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match (bits(w, 22, 25) << 2) | bits(w, 27, 27) {
                0b000101 => Some(Vrlw128),
                0b001101 => Some(Vslw128),
                0b010101 => Some(Vsraw128),
                0b011101 => Some(Vsrw128),
                0b101000 => Some(Vmaxfp128),
                0b101100 => Some(Vminfp128),
                0b110000 => Some(Vmrghw128),
                0b110100 => Some(Vmrglw128),
                0b111000 => Some(Vupkhsb128),
                0b111100 => Some(Vupklsb128),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        7 => Mulli,
        8 => Subfic,
        10 => Cmpli,
        11 => Cmpi,
        12 => Addic,
        13 => AddicRc,
        14 => Addi,
        15 => Addis,
        16 => Bc,
        17 => Sc,
        18 => B,
        19 => {
            if let Some(o) = match bits(w, 21, 30) {
                0b0000000000 => Some(Mcrf),
                0b0000010000 => Some(Bclr),
                0b0000100001 => Some(Crnor),
                0b0010000001 => Some(Crandc),
                0b0010010110 => Some(Isync),
                0b0011000001 => Some(Crxor),
                0b0011100001 => Some(Crnand),
                0b0100000001 => Some(Crand),
                0b0100100001 => Some(Creqv),
                0b0110100001 => Some(Crorc),
                0b0111000001 => Some(Cror),
                0b1000010000 => Some(Bcctr),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        20 => Rlwimi,
        21 => Rlwinm,
        23 => Rlwnm,
        24 => Ori,
        25 => Oris,
        26 => Xori,
        27 => Xoris,
        28 => AndiRc,
        29 => AndisRc,
        30 => {
            if let Some(o) = match bits(w, 27, 29) {
                0b000 => Some(Rldicl),
                0b001 => Some(Rldicr),
                0b010 => Some(Rldic),
                0b011 => Some(Rldimi),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 27, 30) {
                0b1000 => Some(Rldcl),
                0b1001 => Some(Rldcr),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        31 => {
            if let Some(o) = match bits(w, 21, 29) {
                0b110011101 => Some(Sradi),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 21, 30) {
                0b0000000000 => Some(Cmp),
                0b0000000100 => Some(Tw),
                0b0000000110 => Some(Lvsl),
                0b0000000111 => Some(Lvebx),
                0b0000010011 => Some(Mfcr),
                0b0000010100 => Some(Lwarx),
                0b0000010101 => Some(Ldx),
                0b0000010111 => Some(Lwzx),
                0b0000011000 => Some(Slw),
                0b0000011010 => Some(Cntlzw),
                0b0000011011 => Some(Sld),
                0b0000011100 => Some(And),
                0b0000100000 => Some(Cmpl),
                0b0000100110 => Some(Lvsr),
                0b0000100111 => Some(Lvehx),
                0b0000110101 => Some(Ldux),
                0b0000110110 => Some(Dcbst),
                0b0000110111 => Some(Lwzux),
                0b0000111010 => Some(Cntlzd),
                0b0000111100 => Some(Andc),
                0b0001000100 => Some(Td),
                0b0001000111 => Some(Lvewx),
                0b0001010011 => Some(Mfmsr),
                0b0001010100 => Some(Ldarx),
                0b0001010110 => Some(Dcbf),
                0b0001010111 => Some(Lbzx),
                0b0001100111 => Some(Lvx),
                0b0001110111 => Some(Lbzux),
                0b0001111100 => Some(Nor),
                0b0010000111 => Some(Stvebx),
                0b0010010000 => Some(Mtcrf),
                0b0010010010 => Some(Mtmsr),
                0b0010010101 => Some(Stdx),
                0b0010010110 => Some(Stwcx),
                0b0010010111 => Some(Stwx),
                0b0010100111 => Some(Stvehx),
                0b0010110010 => Some(Mtmsrd),
                0b0010110101 => Some(Stdux),
                0b0010110111 => Some(Stwux),
                0b0011000111 => Some(Stvewx),
                0b0011010110 => Some(Stdcx),
                0b0011010111 => Some(Stbx),
                0b0011100111 => Some(Stvx),
                0b0011110110 => Some(Dcbtst),
                0b0011110111 => Some(Stbux),
                0b0100010110 => Some(Dcbt),
                0b0100010111 => Some(Lhzx),
                0b0100011100 => Some(Eqv),
                0b0100110111 => Some(Lhzux),
                0b0100111100 => Some(Xor),
                0b0101010011 => Some(Mfspr),
                0b0101010101 => Some(Lwax),
                0b0101010111 => Some(Lhax),
                0b0101100111 => Some(Lvxl),
                0b0101110011 => Some(Mftb),
                0b0101110101 => Some(Lwaux),
                0b0101110111 => Some(Lhaux),
                0b0110010111 => Some(Sthx),
                0b0110011100 => Some(Orc),
                0b0110110111 => Some(Sthux),
                0b0110111100 => Some(Or),
                0b0111010011 => Some(Mtspr),
                0b0111010110 => Some(Dcbi),
                0b0111011100 => Some(Nand),
                0b0111100111 => Some(Stvxl),
                0b1000000000 => Some(Mcrxr),
                0b1000000111 => Some(Lvlx),
                0b1000010100 => Some(Ldbrx),
                0b1000010101 => Some(Lswx),
                0b1000010110 => Some(Lwbrx),
                0b1000010111 => Some(Lfsx),
                0b1000011000 => Some(Srw),
                0b1000011011 => Some(Srd),
                0b1000100111 => Some(Lvrx),
                0b1000110111 => Some(Lfsux),
                0b1001010101 => Some(Lswi),
                0b1001010110 => Some(Sync),
                0b1001010111 => Some(Lfdx),
                0b1001110111 => Some(Lfdux),
                0b1010000111 => Some(Stvlx),
                0b1010010100 => Some(Stdbrx),
                0b1010010101 => Some(Stswx),
                0b1010010110 => Some(Stwbrx),
                0b1010010111 => Some(Stfsx),
                0b1010100111 => Some(Stvrx),
                0b1010110111 => Some(Stfsux),
                0b1011010101 => Some(Stswi),
                0b1011010111 => Some(Stfdx),
                0b1011110111 => Some(Stfdux),
                0b1100000111 => Some(Lvlxl),
                0b1100010110 => Some(Lhbrx),
                0b1100011000 => Some(Sraw),
                0b1100011010 => Some(Srad),
                0b1100100111 => Some(Lvrxl),
                0b1100111000 => Some(Srawi),
                0b1101010110 => Some(Eieio),
                0b1110000111 => Some(Stvlxl),
                0b1110010110 => Some(Sthbrx),
                0b1110011010 => Some(Extsh),
                0b1110100111 => Some(Stvrxl),
                0b1110111010 => Some(Extsb),
                0b1111010110 => Some(Icbi),
                0b1111010111 => Some(Stfiwx),
                0b1111011010 => Some(Extsw),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 22, 30) {
                0b000001000 => Some(Subfc),
                0b000001001 => Some(Mulhdu),
                0b000001010 => Some(Addc),
                0b000001011 => Some(Mulhwu),
                0b000101000 => Some(Subf),
                0b001001001 => Some(Mulhd),
                0b001001011 => Some(Mulhw),
                0b001101000 => Some(Neg),
                0b010001000 => Some(Subfe),
                0b010001010 => Some(Adde),
                0b011001000 => Some(Subfze),
                0b011001010 => Some(Addze),
                0b011101000 => Some(Subfme),
                0b011101001 => Some(Mulld),
                0b011101010 => Some(Addme),
                0b011101011 => Some(Mullw),
                0b100001010 => Some(Add),
                0b111001001 => Some(Divdu),
                0b111001011 => Some(Divwu),
                0b111101001 => Some(Divd),
                0b111101011 => Some(Divw),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match (bits(w, 6, 10) << 20) | bits(w, 21, 30) {
                0b0000000000000001111110110 => Some(Dcbz),
                0b0000100000000001111110110 => Some(Dcbz128),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        32 => Lwz,
        33 => Lwzu,
        34 => Lbz,
        35 => Lbzu,
        36 => Stw,
        37 => Stwu,
        38 => Stb,
        39 => Stbu,
        40 => Lhz,
        41 => Lhzu,
        42 => Lha,
        43 => Lhau,
        44 => Sth,
        45 => Sthu,
        46 => Lmw,
        47 => Stmw,
        48 => Lfs,
        49 => Lfsu,
        50 => Lfd,
        51 => Lfdu,
        52 => Stfs,
        53 => Stfsu,
        54 => Stfd,
        55 => Stfdu,
        58 => {
            if let Some(o) = match bits(w, 30, 31) {
                0b00 => Some(Ld),
                0b01 => Some(Ldu),
                0b10 => Some(Lwa),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        59 => {
            if let Some(o) = match bits(w, 26, 30) {
                0b10010 => Some(Fdivs),
                0b10100 => Some(Fsubs),
                0b10101 => Some(Fadds),
                0b10110 => Some(Fsqrts),
                0b11000 => Some(Fres),
                0b11001 => Some(Fmuls),
                0b11100 => Some(Fmsubs),
                0b11101 => Some(Fmadds),
                0b11110 => Some(Fnmsubs),
                0b11111 => Some(Fnmadds),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        62 => {
            if let Some(o) = match bits(w, 30, 31) {
                0b00 => Some(Std),
                0b01 => Some(Stdu),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        63 => {
            if let Some(o) = match bits(w, 21, 30) {
                0b0000000000 => Some(Fcmpu),
                0b0000001100 => Some(Frsp),
                0b0000001110 => Some(Fctiw),
                0b0000001111 => Some(Fctiwz),
                0b0000100000 => Some(Fcmpo),
                0b0000100110 => Some(Mtfsb1),
                0b0000101000 => Some(Fneg),
                0b0001000000 => Some(Mcrfs),
                0b0001000110 => Some(Mtfsb0),
                0b0001001000 => Some(Fmr),
                0b0010000110 => Some(Mtfsfi),
                0b0010001000 => Some(Fnabs),
                0b0100001000 => Some(Fabs),
                0b1001000111 => Some(Mffs),
                0b1011000111 => Some(Mtfsf),
                0b1100101110 => Some(Fctid),
                0b1100101111 => Some(Fctidz),
                0b1101001110 => Some(Fcfid),
                _ => None,
            } {
                return o;
            }
            if let Some(o) = match bits(w, 26, 30) {
                0b10010 => Some(Fdiv),
                0b10100 => Some(Fsub),
                0b10101 => Some(Fadd),
                0b10110 => Some(Fsqrt),
                0b10111 => Some(Fsel),
                0b11001 => Some(Fmul),
                0b11010 => Some(Frsqrte),
                0b11100 => Some(Fmsub),
                0b11101 => Some(Fmadd),
                0b11110 => Some(Fnmsub),
                0b11111 => Some(Fnmadd),
                _ => None,
            } {
                return o;
            }
            Invalid
        }
        _ => Invalid,
    }
}
