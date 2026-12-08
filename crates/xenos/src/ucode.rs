//! Xenos microcode: control-flow, ALU and fetch instruction decoding.
//!
//! The microcode is a list of 3-word triplets. The first triplets hold the
//! control-flow instructions (two per triplet, 48 bits each); the rest hold the
//! ALU and fetch instructions that the `exec` control-flow instructions point
//! to. Words are the big-endian values read from the container.

use crate::{err, Result, ShaderKind};

fn bits(w: u32, lo: u32, n: u32) -> u32 {
    (w >> lo) & ((1u32 << n) - 1)
}

fn flag(w: u32, bit: u32) -> bool {
    (w >> bit) & 1 != 0
}

fn signed(w: u32, lo: u32, n: u32) -> i32 {
    let v = bits(w, lo, n);
    ((v << (32 - n)) as i32) >> (32 - n)
}

// ---------------------------------------------------------------------------
// Control flow
// ---------------------------------------------------------------------------

/// What an `exec`-like instruction tests before running its clause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecCond {
    Always,
    /// Boolean constant `b<index>` must equal `condition`.
    Bool { index: u32, condition: bool },
    /// The predicate must equal `condition`.
    Predicate { condition: bool },
}

/// Condition of a jump or call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpCond {
    Always,
    Predicate { condition: bool },
    Bool { index: u32, condition: bool },
}

/// What an `alloc` reserves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocKind {
    None,
    /// Vertex shader position.
    Position,
    /// Vertex shader interpolators, or pixel shader colours.
    Interpolators,
    /// Memory export.
    Memory,
}

/// An `exec`, `cexec` or predicated exec clause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exec {
    pub cond: ExecCond,
    /// First instruction (index of the 3-word triplet).
    pub address: u32,
    pub count: u32,
    /// 2 bits per instruction: bit 0 = fetch, bit 1 = serialize.
    pub sequence: u32,
    /// Ends the shader after the clause.
    pub end: bool,
    pub predicate_clean: bool,
    pub yield_: bool,
}

impl Exec {
    /// Whether the `i`-th instruction of the clause is a fetch.
    pub fn is_fetch(&self, i: u32) -> bool {
        (self.sequence >> (2 * i)) & 1 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfOp {
    Nop,
    Exec(Exec),
    LoopStart { address: u32, repeat: bool, loop_id: u32 },
    LoopEnd { address: u32, loop_id: u32, predicated_break: bool, condition: bool },
    Call { address: u32, cond: JumpCond },
    Return,
    Jump { address: u32, cond: JumpCond },
    Alloc { kind: AllocKind, size: u32 },
    MarkVsFetchDone,
}

/// A decoded control-flow instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cf {
    pub op: CfOp,
    /// Indexing uses `a0` (true) or `aL` (false); meaningless for ops without the field.
    pub abs_addressing: bool,
}

impl Cf {
    /// Short kind name, for statistics (`exec`, `cexec`, `loop`, ...).
    pub fn kind_name(&self) -> &'static str {
        match self.op {
            CfOp::Nop => "nop",
            CfOp::Exec(e) => match e.cond {
                ExecCond::Always => "exec",
                ExecCond::Bool { .. } => "cexec",
                ExecCond::Predicate { .. } => "pexec",
            },
            CfOp::LoopStart { .. } => "loop",
            CfOp::LoopEnd { .. } => "endloop",
            CfOp::Call { .. } => "call",
            CfOp::Return => "ret",
            CfOp::Jump { .. } => "jmp",
            CfOp::Alloc { .. } => "alloc",
            CfOp::MarkVsFetchDone => "mark_vs_fetch_done",
        }
    }
}

/// Splits a control-flow triplet into its two instructions: (32-bit word,
/// upper 16 bits) each.
pub fn unpack_cf(w: [u32; 3]) -> [(u32, u32); 2] {
    [(w[0], w[1] & 0xffff), ((w[1] >> 16) | (w[2] << 16), w[2] >> 16)]
}

/// Decodes one control-flow instruction (`d0` = first 32 bits, `d1` = last 16).
pub fn decode_cf(d0: u32, d1: u32) -> Cf {
    let opcode = bits(d1, 12, 4);
    let abs_addressing = flag(d1, 11);
    let exec = |cond, end, clean| {
        CfOp::Exec(Exec {
            cond,
            address: bits(d0, 0, 12),
            count: bits(d0, 12, 3),
            sequence: bits(d0, 16, 12),
            end,
            predicate_clean: clean,
            yield_: flag(d0, 15),
        })
    };
    let bool_cond = || ExecCond::Bool { index: bits(d1, 2, 8), condition: flag(d1, 10) };
    let jump_cond = || {
        if flag(d0, 13) {
            JumpCond::Always
        } else if flag(d0, 14) {
            JumpCond::Predicate { condition: flag(d1, 10) }
        } else {
            JumpCond::Bool { index: bits(d1, 2, 8), condition: flag(d1, 10) }
        }
    };
    let op = match opcode {
        0 => CfOp::Nop,
        1 => exec(ExecCond::Always, false, flag(d1, 9)),
        2 => exec(ExecCond::Always, true, flag(d1, 9)),
        3 => exec(bool_cond(), false, false),
        4 => exec(bool_cond(), true, false),
        5 => exec(ExecCond::Predicate { condition: flag(d1, 10) }, false, flag(d1, 9)),
        6 => exec(ExecCond::Predicate { condition: flag(d1, 10) }, true, flag(d1, 9)),
        7 => CfOp::LoopStart { address: bits(d0, 0, 13), repeat: flag(d0, 13), loop_id: bits(d0, 16, 5) },
        8 => CfOp::LoopEnd {
            address: bits(d0, 0, 13),
            loop_id: bits(d0, 16, 5),
            predicated_break: flag(d0, 21),
            condition: flag(d1, 10),
        },
        9 => CfOp::Call { address: bits(d0, 0, 13), cond: jump_cond() },
        10 => CfOp::Return,
        11 => CfOp::Jump { address: bits(d0, 0, 13), cond: jump_cond() },
        12 => CfOp::Alloc {
            kind: match bits(d1, 9, 2) {
                0 => AllocKind::None,
                1 => AllocKind::Position,
                2 => AllocKind::Interpolators,
                _ => AllocKind::Memory,
            },
            size: bits(d0, 0, 3),
        },
        13 => exec(bool_cond(), false, true),
        14 => exec(bool_cond(), true, true),
        _ => CfOp::MarkVsFetchDone,
    };
    let has_mode = !matches!(op, CfOp::Nop | CfOp::Alloc { .. } | CfOp::MarkVsFetchDone);
    Cf { op, abs_addressing: has_mode && abs_addressing }
}

// ---------------------------------------------------------------------------
// Opcodes
// ---------------------------------------------------------------------------

macro_rules! opcodes {
    ($(#[$m:meta])* $ty:ident { $($v:ident = $n:expr, $name:expr, $ops:expr, $two:expr;)* }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum $ty { $($v = $n),* }

        impl $ty {
            pub fn from_u8(v: u8) -> Option<Self> {
                match v { $($n => Some(Self::$v),)* _ => None }
            }

            /// Mnemonic.
            pub fn name(self) -> &'static str {
                match self { $(Self::$v => $name),* }
            }

            /// Number of source operands.
            pub fn operand_count(self) -> usize {
                match self { $(Self::$v => $ops),* }
            }

            #[allow(dead_code)]
            fn two_component(self) -> bool {
                match self { $(Self::$v => $two),* }
            }
        }
    };
}

opcodes! {
    /// Scalar ALU opcode (6 bits). Values 41 and 51..=63 are undefined.
    ScalarOp {
        Adds = 0, "adds", 1, true;
        AddsPrev = 1, "adds_prev", 1, false;
        Muls = 2, "muls", 1, true;
        MulsPrev = 3, "muls_prev", 1, false;
        MulsPrev2 = 4, "muls_prev2", 1, true;
        Maxs = 5, "maxs", 1, true;
        Mins = 6, "mins", 1, true;
        Seqs = 7, "seqs", 1, false;
        Sgts = 8, "sgts", 1, false;
        Sges = 9, "sges", 1, false;
        Snes = 10, "snes", 1, false;
        Frcs = 11, "frcs", 1, false;
        Truncs = 12, "truncs", 1, false;
        Floors = 13, "floors", 1, false;
        Exp = 14, "exp", 1, false;
        Logc = 15, "logc", 1, false;
        Log = 16, "log", 1, false;
        Rcpc = 17, "rcpc", 1, false;
        Rcpf = 18, "rcpf", 1, false;
        Rcp = 19, "rcp", 1, false;
        Rsqc = 20, "rsqc", 1, false;
        Rsqf = 21, "rsqf", 1, false;
        Rsq = 22, "rsq", 1, false;
        MaxAs = 23, "maxas", 1, true;
        MaxAsf = 24, "maxasf", 1, true;
        Subs = 25, "subs", 1, true;
        SubsPrev = 26, "subs_prev", 1, false;
        SetpEq = 27, "setp_eq", 1, false;
        SetpNe = 28, "setp_ne", 1, false;
        SetpGt = 29, "setp_gt", 1, false;
        SetpGe = 30, "setp_ge", 1, false;
        SetpInv = 31, "setp_inv", 1, false;
        SetpPop = 32, "setp_pop", 1, false;
        SetpClr = 33, "setp_clr", 0, false;
        SetpRstr = 34, "setp_rstr", 1, false;
        KillsEq = 35, "kills_eq", 1, false;
        KillsGt = 36, "kills_gt", 1, false;
        KillsGe = 37, "kills_ge", 1, false;
        KillsNe = 38, "kills_ne", 1, false;
        KillsOne = 39, "kills_one", 1, false;
        Sqrt = 40, "sqrt", 1, false;
        Mulsc0 = 42, "mulsc", 2, false;
        Mulsc1 = 43, "mulsc", 2, false;
        Addsc0 = 44, "addsc", 2, false;
        Addsc1 = 45, "addsc", 2, false;
        Subsc0 = 46, "subsc", 2, false;
        Subsc1 = 47, "subsc", 2, false;
        Sin = 48, "sin", 1, false;
        Cos = 49, "cos", 1, false;
        RetainPrev = 50, "retain_prev", 0, false;
    }
}

opcodes! {
    /// Vector ALU opcode (5 bits). Values 30 and 31 are undefined.
    VectorOp {
        Add = 0, "add", 2, false;
        Mul = 1, "mul", 2, false;
        Max = 2, "max", 2, false;
        Min = 3, "min", 2, false;
        Seq = 4, "seq", 2, false;
        Sgt = 5, "sgt", 2, false;
        Sge = 6, "sge", 2, false;
        Sne = 7, "sne", 2, false;
        Frc = 8, "frc", 1, false;
        Trunc = 9, "trunc", 1, false;
        Floor = 10, "floor", 1, false;
        Mad = 11, "mad", 3, false;
        CndEq = 12, "cndeq", 3, false;
        CndGe = 13, "cndge", 3, false;
        CndGt = 14, "cndgt", 3, false;
        Dp4 = 15, "dp4", 2, false;
        Dp3 = 16, "dp3", 2, false;
        Dp2Add = 17, "dp2add", 3, false;
        Cube = 18, "cube", 2, false;
        Max4 = 19, "max4", 1, false;
        SetpEqPush = 20, "setp_eq_push", 2, false;
        SetpNePush = 21, "setp_ne_push", 2, false;
        SetpGtPush = 22, "setp_gt_push", 2, false;
        SetpGePush = 23, "setp_ge_push", 2, false;
        KillEq = 24, "kill_eq", 2, false;
        KillGt = 25, "kill_gt", 2, false;
        KillGe = 26, "kill_ge", 2, false;
        KillNe = 27, "kill_ne", 2, false;
        Dst = 28, "dst", 2, false;
        MaxA = 29, "maxa", 2, false;
    }
}

impl ScalarOp {
    /// The two-operand constant-and-register forms (`mulsc`, `addsc`, `subsc`).
    pub fn is_const_reg_form(self) -> bool {
        self.operand_count() == 2
    }

    /// Whether the single operand has two components (`a` and `b`).
    pub fn single_operand_is_two_component(self) -> bool {
        self.two_component()
    }
}

// ---------------------------------------------------------------------------
// ALU
// ---------------------------------------------------------------------------

/// One of the three ALU source slots, as encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AluSrc {
    /// 8-bit register field: a float constant index, or for a temporary:
    /// bits 0..5 = register, bit 6 = relative, bit 7 = absolute value.
    pub reg: u8,
    /// Temporary register (true) or float constant (false).
    pub is_temp: bool,
    /// 8-bit swizzle, 2 bits per component.
    pub swizzle: u8,
    pub negate: bool,
}

/// A decoded ALU instruction: a vector operation and a scalar operation executed together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alu {
    pub vector_op: VectorOp,
    pub scalar_op: ScalarOp,
    pub predicated: bool,
    pub pred_condition: bool,
    /// Both destinations are export registers (the destination is `vector_dest`).
    pub export: bool,
    pub abs_constants: bool,
    pub vector_dest: u8,
    pub vector_dest_rel: bool,
    pub vector_mask: u8,
    pub vector_clamp: bool,
    pub scalar_dest: u8,
    pub scalar_dest_rel: bool,
    pub scalar_mask: u8,
    pub scalar_clamp: bool,
    pub src: [AluSrc; 3],
    pub const_0_rel_abs: bool,
    pub const_1_rel_abs: bool,
    pub const_address_register_relative: bool,
}

/// Swizzle source of one component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sw {
    X,
    Y,
    Z,
    W,
    Zero,
    One,
}

impl Sw {
    pub const XYZW: [Sw; 4] = [Sw::X, Sw::Y, Sw::Z, Sw::W];

    pub fn from_index(i: u32) -> Sw {
        Self::XYZW[(i & 3) as usize]
    }

    pub fn ch(self) -> char {
        ['x', 'y', 'z', 'w', '0', '1'][self as usize]
    }
}

/// How a register index is offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexMode {
    Absolute,
    /// `[n+a0]`
    A0,
    /// `[n+aL]`
    Loop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrcFile {
    Register,
    Constant,
}

/// A decoded source operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Operand {
    pub negate: bool,
    pub abs: bool,
    pub file: SrcFile,
    pub index: u32,
    pub mode: IndexMode,
    /// Used components, `count` of them (1, 2 or 4).
    pub comps: [Sw; 4],
    pub count: u8,
}

impl Operand {
    pub fn is_standard_swizzle(&self) -> bool {
        self.count == 4 && self.comps == Sw::XYZW
    }
}

/// Where a result goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Register,
    Interpolator,
    Position,
    /// Point size, edge flag, kill vertex.
    PointSize,
    ExportAddress,
    ExportData,
    Color,
    Depth,
}

/// A decoded destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AluResult {
    pub target: Target,
    pub index: u32,
    pub mode: IndexMode,
    /// Written components (bit 0 = x), including those set to a constant.
    pub mask: u8,
    /// Value written to each component: a source component, or a constant 0 or 1.
    pub comps: [Sw; 4],
    pub clamp: bool,
}

impl Alu {
    fn decode(w: [u32; 3]) -> Result<Alu> {
        let vop = bits(w[2], 24, 5) as u8;
        let sop = bits(w[0], 26, 6) as u8;
        let Some(vector_op) = VectorOp::from_u8(vop) else { return err(format!("ALU: undefined vector opcode {vop}")) };
        let Some(scalar_op) = ScalarOp::from_u8(sop) else { return err(format!("ALU: undefined scalar opcode {sop}")) };
        let src = |i: u32| AluSrc {
            reg: bits(w[2], 8 * (3 - i), 8) as u8,
            is_temp: flag(w[2], 31 - (i - 1)),
            swizzle: bits(w[1], 8 * (3 - i), 8) as u8,
            negate: flag(w[1], 24 + (3 - i)),
        };
        Ok(Alu {
            vector_op,
            scalar_op,
            predicated: flag(w[1], 28),
            pred_condition: flag(w[1], 27),
            export: flag(w[0], 15),
            abs_constants: flag(w[0], 7),
            vector_dest: bits(w[0], 0, 6) as u8,
            vector_dest_rel: flag(w[0], 6),
            vector_mask: bits(w[0], 16, 4) as u8,
            vector_clamp: flag(w[0], 24),
            scalar_dest: bits(w[0], 8, 6) as u8,
            scalar_dest_rel: flag(w[0], 14),
            scalar_mask: bits(w[0], 20, 4) as u8,
            scalar_clamp: flag(w[0], 25),
            src: [src(1), src(2), src(3)],
            const_0_rel_abs: flag(w[1], 31),
            const_1_rel_abs: flag(w[1], 30),
            const_address_register_relative: flag(w[1], 29),
        })
    }

    /// Whether source `i` (0..3), a constant, is dynamically indexed.
    pub fn src_const_is_addressed(&self, i: usize) -> bool {
        let t = |k: usize| self.src[k].is_temp;
        match i {
            0 => self.const_0_rel_abs,
            1 => {
                if t(0) {
                    self.const_0_rel_abs
                } else {
                    self.const_1_rel_abs
                }
            }
            _ => {
                if t(0) && t(1) {
                    self.const_0_rel_abs
                } else {
                    self.const_1_rel_abs
                }
            }
        }
    }

    /// The temporary register of the `mulsc`/`addsc`/`subsc` forms, packed in the
    /// opcode, the third selector and the swizzle of source 3.
    pub fn scalar_const_reg_op_temp(&self) -> u32 {
        (u32::from(self.scalar_op as u8) & 1) | (u32::from(self.src[2].is_temp) << 1) | (u32::from(self.src[2].swizzle) & 0x3c)
    }

    fn const_addr_mode(&self) -> IndexMode {
        if self.const_address_register_relative {
            IndexMode::A0
        } else {
            IndexMode::Loop
        }
    }

    /// A source operand (`i` in 0..3) with `count` components (1, 2 or 4).
    pub fn operand(&self, i: usize, count: u8) -> Operand {
        let s = self.src[i];
        let (file, index, mode, abs) = if s.is_temp {
            (
                SrcFile::Register,
                u32::from(s.reg & 0x3f),
                if s.reg & 0x40 != 0 { IndexMode::Loop } else { IndexMode::Absolute },
                s.reg & 0x80 != 0,
            )
        } else {
            (
                SrcFile::Constant,
                u32::from(s.reg),
                if self.src_const_is_addressed(i) { self.const_addr_mode() } else { IndexMode::Absolute },
                self.abs_constants,
            )
        };
        let comp = |k: u32| Sw::from_index((u32::from(s.swizzle) >> (2 * k)) + k);
        let mut comps = Sw::XYZW;
        match count {
            1 => comps[0] = comp(3),
            2 => {
                comps[0] = comp(3);
                comps[1] = comp(0);
            }
            _ => {
                for (k, c) in comps.iter_mut().enumerate() {
                    *c = comp(k as u32);
                }
            }
        }
        Operand { negate: s.negate, abs, file, index, mode, comps, count }
    }

    /// The vector operands.
    pub fn vector_operands(&self) -> Vec<Operand> {
        (0..self.vector_op.operand_count()).map(|i| self.operand(i, 4)).collect()
    }

    /// The scalar operands: `[a]`, `[a, b]` (two-component form), or for
    /// `mulsc`/`addsc`/`subsc` the constant `a` and the temporary `b`.
    pub fn scalar_operands(&self) -> Vec<Operand> {
        let op = self.scalar_op;
        match op.operand_count() {
            0 => vec![],
            1 => vec![self.operand(2, if op.single_operand_is_two_component() { 2 } else { 1 })],
            _ => {
                let s3 = self.src[2];
                let mut a = self.operand(2, 1);
                a.file = SrcFile::Constant;
                a.index = u32::from(s3.reg);
                a.abs = self.abs_constants;
                a.mode = if self.src_const_is_addressed(2) { self.const_addr_mode() } else { IndexMode::Absolute };
                let mut b = a;
                b.file = SrcFile::Register;
                b.index = self.scalar_const_reg_op_temp();
                b.mode = IndexMode::Absolute;
                b.comps[0] = Sw::from_index(u32::from(s3.swizzle));
                b.abs = self.abs_constants;
                vec![a, b]
            }
        }
    }

    fn export_target(&self, kind: ShaderKind) -> Result<(Target, u32)> {
        let r = u32::from(self.vector_dest);
        Ok(match (r, kind) {
            (32, _) => (Target::ExportAddress, 0),
            (33..=37, _) => (Target::ExportData, r - 33),
            (0..=15, ShaderKind::Vertex) => (Target::Interpolator, r),
            (62, ShaderKind::Vertex) => (Target::Position, 0),
            (63, ShaderKind::Vertex) => (Target::PointSize, 0),
            (0..=3, ShaderKind::Pixel) => (Target::Color, r),
            (61, ShaderKind::Pixel) => (Target::Depth, 0),
            _ => return err(format!("ALU: undefined export register {r} in a {} shader", kind.name())),
        })
    }

    fn masks(&self) -> (u8, u8, u8, u8) {
        let (v, s) = (self.vector_mask, self.scalar_mask);
        if !self.export {
            return (v, s, 0, 0);
        }
        let c0 = if self.scalar_dest_rel { 0xf & !(v | s) } else { 0 };
        (v & !s, s & !v, c0, v & s)
    }

    /// The destination of the vector operation, which also covers the components
    /// forced to constant 0 or 1 in exports.
    pub fn vector_result(&self, kind: ShaderKind) -> Result<AluResult> {
        let (vm, _, c0, c1) = self.masks();
        let (target, index, mode) = if self.export {
            let (t, i) = self.export_target(kind)?;
            (t, i, IndexMode::Absolute)
        } else {
            (Target::Register, u32::from(self.vector_dest), if self.vector_dest_rel { IndexMode::Loop } else { IndexMode::Absolute })
        };
        let mut comps = Sw::XYZW;
        for (k, c) in comps.iter_mut().enumerate() {
            if c0 >> k & 1 != 0 {
                *c = Sw::Zero;
            } else if c1 >> k & 1 != 0 {
                *c = Sw::One;
            }
        }
        Ok(AluResult { target, index, mode, mask: vm | c0 | c1, comps, clamp: self.vector_clamp })
    }

    /// The destination of the scalar operation.
    pub fn scalar_result(&self, kind: ShaderKind) -> Result<AluResult> {
        let (_, sm, _, _) = self.masks();
        let (target, index, mode) = if self.export {
            let (t, i) = self.export_target(kind)?;
            (t, i, IndexMode::Absolute)
        } else {
            (Target::Register, u32::from(self.scalar_dest), if self.scalar_dest_rel { IndexMode::Loop } else { IndexMode::Absolute })
        };
        Ok(AluResult { target, index, mode, mask: sm, comps: Sw::XYZW, clamp: self.scalar_clamp })
    }

    /// The vector half does nothing (`max r0._, r0, r0`).
    pub fn vector_is_default_nop(&self, kind: ShaderKind) -> bool {
        let Ok(r) = self.vector_result(kind) else { return false };
        let std_r0 = |o: Operand| {
            o.file == SrcFile::Register && o.index == 0 && o.mode == IndexMode::Absolute && !o.negate && !o.abs && o.is_standard_swizzle()
        };
        let ops = self.vector_operands();
        if self.vector_op != VectorOp::Max || r.mask != 0 || r.clamp || !std_r0(ops[0]) || !std_r0(ops[1]) {
            return false;
        }
        if r.target == Target::Register {
            r.index == 0 && r.mode == IndexMode::Absolute
        } else {
            self.scalar_is_default_nop(kind)
        }
    }

    /// The scalar half does nothing (`retain_prev r0._`).
    pub fn scalar_is_default_nop(&self, kind: ShaderKind) -> bool {
        let Ok(r) = self.scalar_result(kind) else { return false };
        if self.scalar_op != ScalarOp::RetainPrev || r.mask != 0 || r.clamp {
            return false;
        }
        r.target != Target::Register || (r.index == 0 && r.mode == IndexMode::Absolute)
    }
}

// ---------------------------------------------------------------------------
// Fetch
// ---------------------------------------------------------------------------

/// Destination swizzle of a fetch, per component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchDest {
    Comp(Sw),
    /// Keep the current value (component not written).
    Keep,
}

fn fetch_dest_swizzle(swz: u32) -> Result<[FetchDest; 4]> {
    let mut out = [FetchDest::Keep; 4];
    for (i, o) in out.iter_mut().enumerate() {
        *o = match bits(swz, 3 * i as u32, 3) {
            0 => FetchDest::Comp(Sw::X),
            1 => FetchDest::Comp(Sw::Y),
            2 => FetchDest::Comp(Sw::Z),
            3 => FetchDest::Comp(Sw::W),
            4 => FetchDest::Comp(Sw::Zero),
            5 => FetchDest::Comp(Sw::One),
            7 => FetchDest::Keep,
            v => return err(format!("fetch: undefined destination swizzle {v}")),
        };
    }
    Ok(out)
}

/// Vertex data formats the microcode can name (`xenos::VertexFormat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexFormat(pub u8);

impl VertexFormat {
    pub fn name(self) -> Option<&'static str> {
        Some(match self.0 {
            0 => return None,
            6 => "FMT_8_8_8_8",
            7 => "FMT_2_10_10_10",
            16 => "FMT_10_11_11",
            17 => "FMT_11_11_10",
            25 => "FMT_16_16",
            26 => "FMT_16_16_16_16",
            31 => "FMT_16_16_FLOAT",
            32 => "FMT_16_16_16_16_FLOAT",
            33 => "FMT_32",
            34 => "FMT_32_32",
            35 => "FMT_32_32_32_32",
            36 => "FMT_32_FLOAT",
            37 => "FMT_32_32_FLOAT",
            38 => "FMT_32_32_32_32_FLOAT",
            57 => "FMT_32_32_32_FLOAT",
            _ => return None,
        })
    }

    pub fn is_defined(self) -> bool {
        self.0 == 0 || self.name().is_some()
    }
}

/// A `vfetch_full` or `vfetch_mini` instruction. A mini fetch reuses the source,
/// fetch constant, stride and index rounding of the previous full fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexFetch {
    pub predicated: bool,
    pub pred_condition: bool,
    pub is_mini: bool,
    /// Fetch constant index (0..96): `const_index * 3 + const_index_sel`.
    pub fetch_constant: u32,
    pub dest: u32,
    pub dest_rel: bool,
    pub dest_swizzle: [FetchDest; 4],
    pub src: u32,
    pub src_rel: bool,
    /// Source component (0..4).
    pub src_comp: Sw,
    pub prefetch_count: u32,
    pub format: VertexFormat,
    /// Exponent adjust, -32..31.
    pub exp_adjust: i32,
    pub signed: bool,
    pub integer: bool,
    /// Signed repeating fraction mode bit.
    pub signed_rf_mode: bool,
    pub index_rounded: bool,
    /// Dword stride.
    pub stride: u32,
    /// Dword offset.
    pub offset: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dimension {
    D1,
    D2,
    D3,
    Cube,
}

impl Dimension {
    pub fn components(self) -> u8 {
        match self {
            Dimension::D1 => 1,
            Dimension::D2 => 2,
            Dimension::D3 | Dimension::Cube => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Point,
    Linear,
    BaseMap,
    /// Use the filter of the fetch constant.
    UseFetchConst,
}

impl Filter {
    fn from_u32(v: u32) -> Filter {
        [Filter::Point, Filter::Linear, Filter::BaseMap, Filter::UseFetchConst][v as usize & 3]
    }

    pub fn name(self) -> &'static str {
        match self {
            Filter::Point => "point",
            Filter::Linear => "linear",
            Filter::BaseMap => "basemap",
            Filter::UseFetchConst => "keep",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aniso {
    Disabled,
    Max1,
    Max2,
    Max4,
    Max8,
    Max16,
    UseFetchConst,
}

impl Aniso {
    pub fn name(self) -> &'static str {
        match self {
            Aniso::Disabled => "disabled",
            Aniso::Max1 => "max1to1",
            Aniso::Max2 => "max2to1",
            Aniso::Max4 => "max4to1",
            Aniso::Max8 => "max8to1",
            Aniso::Max16 => "max16to1",
            Aniso::UseFetchConst => "keep",
        }
    }
}

/// The fetch opcodes that address a texture (all but `vfetch`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexOp {
    Fetch,
    BorderColorFrac,
    ComputedLod,
    Gradients,
    Weights,
    SetLod,
    SetGradientsH,
    SetGradientsV,
}

impl TexOp {
    fn from_u32(v: u32) -> Option<TexOp> {
        Some(match v {
            1 => TexOp::Fetch,
            16 => TexOp::BorderColorFrac,
            17 => TexOp::ComputedLod,
            18 => TexOp::Gradients,
            19 => TexOp::Weights,
            24 => TexOp::SetLod,
            25 => TexOp::SetGradientsH,
            26 => TexOp::SetGradientsV,
            _ => return None,
        })
    }

    pub fn has_dest(self) -> bool {
        !matches!(self, TexOp::SetLod | TexOp::SetGradientsH | TexOp::SetGradientsV)
    }
}

/// A texture fetch family instruction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextureFetch {
    pub op: TexOp,
    pub predicated: bool,
    pub pred_condition: bool,
    pub fetch_constant: u32,
    pub dest: u32,
    pub dest_rel: bool,
    pub dest_swizzle: [FetchDest; 4],
    pub src: u32,
    pub src_rel: bool,
    /// Source components, 3 entries (2-bit fields of the 6-bit swizzle).
    pub src_swizzle: [Sw; 3],
    pub dimension: Dimension,
    pub fetch_valid_only: bool,
    pub unnormalized: bool,
    pub mag: Filter,
    pub min: Filter,
    pub mip: Filter,
    pub aniso: Aniso,
    pub vol_mag: Filter,
    pub vol_min: Filter,
    pub use_computed_lod: bool,
    pub use_register_lod: bool,
    pub use_register_gradients: bool,
    pub lod_bias: f32,
    pub offset: [f32; 3],
}

impl TextureFetch {
    /// Number of source components the opcode reads.
    pub fn src_components(&self) -> u8 {
        match self.op {
            TexOp::Gradients => 2,
            TexOp::SetLod => 1,
            TexOp::SetGradientsH | TexOp::SetGradientsV => 3,
            _ => self.dimension.components(),
        }
    }
}

fn decode_vertex_fetch(w: [u32; 3]) -> Result<VertexFetch> {
    let format = VertexFormat(bits(w[1], 16, 6) as u8);
    if !format.is_defined() {
        return err(format!("vfetch: undefined data format {}", format.0));
    }
    Ok(VertexFetch {
        predicated: flag(w[1], 31),
        pred_condition: flag(w[2], 31),
        is_mini: flag(w[1], 30),
        fetch_constant: bits(w[0], 20, 5) * 3 + bits(w[0], 25, 2),
        dest: bits(w[0], 12, 6),
        dest_rel: flag(w[0], 18),
        dest_swizzle: fetch_dest_swizzle(bits(w[1], 0, 12))?,
        src: bits(w[0], 5, 6),
        src_rel: flag(w[0], 11),
        src_comp: Sw::from_index(bits(w[0], 30, 2)),
        prefetch_count: bits(w[0], 27, 3),
        format,
        exp_adjust: signed(w[1], 24, 6),
        signed: flag(w[1], 12),
        integer: flag(w[1], 13),
        signed_rf_mode: flag(w[1], 14),
        index_rounded: flag(w[1], 15),
        stride: bits(w[2], 0, 8),
        offset: signed(w[2], 8, 23),
    })
}

fn decode_texture_fetch(op: TexOp, w: [u32; 3]) -> Result<TextureFetch> {
    let aniso = match bits(w[1], 18, 3) {
        0 => Aniso::Disabled,
        1 => Aniso::Max1,
        2 => Aniso::Max2,
        3 => Aniso::Max4,
        4 => Aniso::Max8,
        5 => Aniso::Max16,
        7 => Aniso::UseFetchConst,
        v => return err(format!("tfetch: undefined aniso filter {v}")),
    };
    let s = bits(w[0], 26, 6);
    Ok(TextureFetch {
        op,
        predicated: flag(w[1], 31),
        pred_condition: flag(w[2], 31),
        fetch_constant: bits(w[0], 20, 5),
        dest: bits(w[0], 12, 6),
        dest_rel: flag(w[0], 18),
        dest_swizzle: fetch_dest_swizzle(bits(w[1], 0, 12))?,
        src: bits(w[0], 5, 6),
        src_rel: flag(w[0], 11),
        src_swizzle: [Sw::from_index(s), Sw::from_index(s >> 2), Sw::from_index(s >> 4)],
        dimension: [Dimension::D1, Dimension::D2, Dimension::D3, Dimension::Cube][bits(w[2], 14, 2) as usize],
        fetch_valid_only: flag(w[0], 19),
        unnormalized: flag(w[0], 25),
        mag: Filter::from_u32(bits(w[1], 12, 2)),
        min: Filter::from_u32(bits(w[1], 14, 2)),
        mip: Filter::from_u32(bits(w[1], 16, 2)),
        aniso,
        vol_mag: Filter::from_u32(bits(w[1], 24, 2)),
        vol_min: Filter::from_u32(bits(w[1], 26, 2)),
        use_computed_lod: flag(w[1], 28),
        use_register_lod: flag(w[1], 29),
        use_register_gradients: flag(w[2], 0),
        lod_bias: signed(w[2], 2, 7) as f32 / 16.0,
        offset: [signed(w[2], 16, 5) as f32 * 0.5, signed(w[2], 21, 5) as f32 * 0.5, signed(w[2], 26, 5) as f32 * 0.5],
    })
}

// ---------------------------------------------------------------------------
// Program
// ---------------------------------------------------------------------------

/// An instruction of an exec clause.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Instr {
    Alu(Alu),
    VertexFetch(VertexFetch),
    TextureFetch(TextureFetch),
}

/// What a program uses, for statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Features {
    /// Count of each control-flow kind.
    pub cf_kinds: std::collections::BTreeMap<&'static str, usize>,
    /// Anything other than plain exec, alloc, ALU and fetch: loops, jumps, calls,
    /// conditional exec, predicates, kills, address register writes, special fetches.
    pub special: std::collections::BTreeSet<String>,
}

/// A decoded shader: its control-flow instructions and the instructions they execute.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub kind: ShaderKind,
    /// Control-flow instructions (two per leading triplet).
    pub cf: Vec<Cf>,
    /// Instruction of each triplet reached by an exec clause (`None` elsewhere).
    pub instrs: Vec<Option<Instr>>,
}

/// Number of words of the microcode that `words` starts with, when the buffer extends past its end: the control
/// flow, then the instructions up to the end of the last clause an `exec` reaches (the way [`Program::decode`]
/// finds where the control flow ends). `words` must hold at least the control flow and the clauses.
pub fn microcode_len(words: &[u32]) -> usize {
    let n = words.len() / 3;
    let (mut bound, mut end) = (n, 0usize);
    let mut i = 0;
    while i < n && i < bound {
        for (d0, d1) in unpack_cf([words[3 * i], words[3 * i + 1], words[3 * i + 2]]) {
            if let CfOp::Exec(e) = decode_cf(d0, d1).op {
                bound = bound.min(e.address as usize);
                end = end.max((e.address + e.count) as usize);
            }
        }
        i += 1;
    }
    3 * end.max(bound.min(n))
}

/// Where the microcode of a vertex shader starts in a buffer that may begin with a literal pool: Far Cry 3's
/// shader objects point at the pool (vec4 constants, copied to the top of the constant file) when the shader
/// has literals, at the code otherwise, and keep no size for it. Tries each 4-word boundary and keeps the first
/// where the code decodes and exports a position. Returns `(literal words, code words)`.
pub fn locate_vertex_microcode(window: &[u32]) -> Option<(usize, usize)> {
    (0..=window.len().min(0x100).saturating_sub(3)).step_by(4).find_map(|lit| {
        let n = microcode_len(&window[lit..]);
        let code = window.get(lit..lit + n).filter(|_| n > 0)?;
        Program::decode(code, ShaderKind::Vertex).ok().filter(Program::writes_position)?;
        Some((lit, n))
    })
}

impl Program {
    /// True when some instruction exports to the position register.
    pub fn writes_position(&self) -> bool {
        let kind = self.kind;
        self.instrs.iter().flatten().any(|i| match i {
            Instr::Alu(a) => {
                a.export
                    && (a.vector_result(kind).is_ok_and(|r| r.target == Target::Position && r.mask != 0)
                        || a.scalar_result(kind).is_ok_and(|r| r.target == Target::Position && r.mask != 0))
            }
            _ => false,
        })
    }

    /// Decodes microcode words. Fails on any word that has no defined meaning:
    /// an undefined ALU or fetch opcode, an undefined enum value, a clause that
    /// runs past the end, or an instruction reached both as ALU and as fetch.
    pub fn decode(words: &[u32], kind: ShaderKind) -> Result<Program> {
        if !words.len().is_multiple_of(3) {
            return err(format!("microcode: {} words is not a whole number of triplets", words.len()));
        }
        let n = words.len() / 3;
        let triplet = |i: usize| [words[3 * i], words[3 * i + 1], words[3 * i + 2]];
        // The control flow ends where the first exec's instructions start.
        let mut bound = n;
        for i in 0..n {
            if i >= bound {
                break;
            }
            for (d0, d1) in unpack_cf(triplet(i)) {
                if let CfOp::Exec(e) = decode_cf(d0, d1).op {
                    bound = bound.min(e.address as usize);
                }
            }
        }
        let mut cf = Vec::with_capacity(2 * bound);
        for i in 0..bound {
            for (d0, d1) in unpack_cf(triplet(i)) {
                cf.push(decode_cf(d0, d1));
            }
        }
        let mut instrs: Vec<Option<Instr>> = vec![None; n];
        for (ci, c) in cf.iter().enumerate() {
            let CfOp::Exec(e) = c.op else { continue };
            for k in 0..e.count {
                let a = (e.address + k) as usize;
                let ctx = |m: String| format!("microcode: cf {}.{} clause instruction {a}: {m}", ci / 2, ci % 2);
                if a >= n {
                    return err(ctx(format!("past the end ({n} instructions)")));
                }
                let w = triplet(a);
                let ins = if e.is_fetch(k) {
                    let opc = bits(w[0], 0, 5);
                    if opc == 0 {
                        Instr::VertexFetch(decode_vertex_fetch(w).map_err(|x| crate::Error(ctx(x.0)))?)
                    } else {
                        let Some(op) = TexOp::from_u32(opc) else { return err(ctx(format!("undefined fetch opcode {opc}"))) };
                        Instr::TextureFetch(decode_texture_fetch(op, w).map_err(|x| crate::Error(ctx(x.0)))?)
                    }
                } else {
                    let a = Alu::decode(w).map_err(|x| crate::Error(ctx(x.0)))?;
                    a.vector_result(kind).and_then(|_| a.scalar_result(kind)).map_err(|x| crate::Error(ctx(x.0)))?;
                    Instr::Alu(a)
                };
                match &instrs[a] {
                    None => instrs[a] = Some(ins),
                    Some(prev) if std::mem::discriminant(prev) == std::mem::discriminant(&ins) => {}
                    Some(_) => return err(ctx("reached both as ALU and as fetch".into())),
                }
            }
        }
        Ok(Program { kind, cf, instrs })
    }

    /// Number of instructions reached by exec clauses.
    pub fn instruction_count(&self) -> usize {
        self.instrs.iter().flatten().count()
    }

    /// What the program uses beyond plain exec, ALU and fetch instructions.
    pub fn features(&self) -> Features {
        let mut f = Features::default();
        for c in &self.cf {
            *f.cf_kinds.entry(c.kind_name()).or_default() += 1;
            if !matches!(c.op, CfOp::Nop | CfOp::Alloc { .. } | CfOp::Exec(Exec { cond: ExecCond::Always, .. })) {
                f.special.insert(c.kind_name().to_string());
            }
        }
        for i in self.instrs.iter().flatten() {
            match i {
                Instr::Alu(a) => {
                    for n in [a.vector_op.name(), a.scalar_op.name()] {
                        if n.starts_with("setp") || n.starts_with("kill") || n.starts_with("maxa") {
                            f.special.insert(n.to_string());
                        }
                    }
                    if a.predicated {
                        f.special.insert("predicated".into());
                    }
                }
                Instr::VertexFetch(v) => {
                    if v.predicated {
                        f.special.insert("predicated".into());
                    }
                }
                Instr::TextureFetch(t) => {
                    if t.op != TexOp::Fetch {
                        f.special.insert(format!("{:?}", t.op));
                    }
                    if t.predicated {
                        f.special.insert("predicated".into());
                    }
                }
            }
        }
        f
    }

    /// Triplets after the control flow that no clause reaches.
    pub fn unreferenced(&self) -> Vec<usize> {
        (self.cf.len() / 2..self.instrs.len()).filter(|&i| self.instrs[i].is_none()).collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn microcode_len_follows_the_last_exec() {
        // three control-flow triplets (execs at 3+1, 4+2 and 6+2) followed by instructions and garbage
        let mut w = vec![0x1001_1003, 0x1200, 0xc200_0000, 0x2004, 0x1200, 0xc400_0000, 0x2006, 0x2200, 0];
        w.extend([0xdead_beef; 30]);
        assert_eq!(microcode_len(&w), 24);
    }

    use super::*;

    #[test]
    fn finds_vertex_microcode_behind_a_literal_pool() {
        // fetch + three ALU triplets with an exec of each kind (position export in the second)
        let code = [
            0x1001_1003, 0x1200, 0xc200_0000, 0x2004, 0x1200, 0xc400_0000, 0x2006, 0x2200, 0, 0x05f8_0000, 0x0039_3fc8, 3,
            0xc803_0000, 0x00b0_b01a, 0x8b00_4848, 0xc88b_c03e, 0x00b0_b000, 0xe200_0000, 0x2440_8000, 0x6c, 0xe200_0080,
            0xc803_8000, 0x00b0_b0b0, 0x8b00_1819,
        ];
        assert_eq!(locate_vertex_microcode(&code), Some((0, 24)));
        let mut pooled = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xbf80_0000, 0x4000_0000, 0, 0];
        pooled.extend(code);
        pooled.extend([0; 40]);
        assert_eq!(locate_vertex_microcode(&pooled), Some((16, 24)));
        assert_eq!(locate_vertex_microcode(&[0; 64]), None);
    }

    #[test]
    fn decodes_control_flow_pair() {
        // exec addr 3 count 2 sequence 0b0101 (two fetches) + alloc position.
        let [a, b] = unpack_cf([0x3005_2003, 0x0000_1200, 0xc200_0000]);
        let Cf { op: CfOp::Exec(e), .. } = decode_cf(a.0, a.1) else { panic!() };
        assert_eq!((e.address, e.count, e.sequence, e.end), (3, 2, 5, false));
        assert!(e.is_fetch(0) && e.is_fetch(1) && e.predicate_clean);
        assert_eq!(decode_cf(b.0, b.1).op, CfOp::Alloc { kind: AllocKind::Position, size: 0 });
    }

    #[test]
    fn decodes_cond_exec_and_loop() {
        // cexece !b5 addr 7 count 1: opcode 4, bool 5, condition 0.
        let c = decode_cf(0x0000_1007, 4 << 12 | 5 << 2);
        let CfOp::Exec(e) = c.op else { panic!() };
        assert_eq!(e.cond, ExecCond::Bool { index: 5, condition: false });
        assert!(e.end && !e.predicate_clean);
        let c = decode_cf(0x0003_0009, 7 << 12 | 1 << 11);
        assert_eq!(c.op, CfOp::LoopStart { address: 9, repeat: false, loop_id: 3 });
        assert!(c.abs_addressing);
        let c = decode_cf(0, 11 << 12 | 1 << 10 | 3 << 2);
        assert_eq!(c.op, CfOp::Jump { address: 0, cond: JumpCond::Bool { index: 3, condition: true } });
    }

    #[test]
    fn decodes_alu_export() {
        // mov oPos.x, c? : vector_dest 62 export, mask x, retain_prev, add-like op.
        let a = Alu::decode([0xc801_803e, 0x00a7_a700, 0xaf01_0000]).unwrap();
        assert!(a.export);
        assert_eq!((a.vector_dest, a.vector_mask, a.scalar_mask), (62, 1, 0));
        assert_eq!(a.scalar_op, ScalarOp::RetainPrev);
        let r = a.vector_result(ShaderKind::Vertex).unwrap();
        assert_eq!((r.target, r.mask), (Target::Position, 1));
        assert!(a.vector_result(ShaderKind::Pixel).is_err());
    }

    #[test]
    fn rejects_undefined_opcodes() {
        // Scalar opcode 41 (undefined) in bits 26..31 of word 0.
        assert!(Alu::decode([41 << 26, 0, 0]).is_err());
        assert!(Alu::decode([0, 0, 30 << 24]).is_err());
        assert!(Alu::decode([50 << 26, 0, 0]).is_ok());
        // Fetch opcode 2 is undefined.
        let words = [0x0001_1001, 0x0000_1200, 0, 2, 0, 0, 0, 0, 0];
        assert!(Program::decode(&words, ShaderKind::Pixel).is_err());
    }

    #[test]
    fn decodes_program_with_fetch_and_alu() {
        // triplet 0: exec addr 1 count 2 seq 0b01 (fetch, alu) + nop; triplet 1: tfetch2D; 2: ALU nop.
        let words = [
            0x0001_2001, 0x0000_1200, 0x0000_0000, // exec @1 count 2, fetch then ALU
            0x0000_1001, 0x0000_0000, 0x0000_0000, // opcode 1 = texture fetch, dimension 2D? set below
            0x0000_0000, 0x0000_0000, 0x0000_0000, // ALU: max r0._, r0, r0 style zero word
        ];
        let mut w = words;
        w[5] = 1 << 14; // dimension 2D
        let p = Program::decode(&w, ShaderKind::Pixel).unwrap();
        assert_eq!(p.cf.len(), 2);
        assert_eq!(p.instruction_count(), 2);
        let Some(Instr::TextureFetch(t)) = p.instrs[1] else { panic!() };
        assert_eq!((t.op, t.dimension), (TexOp::Fetch, Dimension::D2));
        assert!(matches!(p.instrs[2], Some(Instr::Alu(_))));
        assert!(p.unreferenced().is_empty());
    }
}
