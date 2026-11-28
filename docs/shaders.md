# Xenos shaders: microcode to SPIR-V

Step 5.3 of `bootanim.md` §6. The 17 shaders of the boot animation (S0..S16, list in `bootanim.md`, "Frame
anatomy") are translated ahead of time, at recompile time, from the XDK shader container to SPIR-V. Nothing
is translated while the game runs, and no GPU command stream is read (decided 2026-11-28).

Reference for the microcode: Xenia, read only, in the fetched clone `target/xenia-tests` (BSD licence; we
reimplement, we do not copy): `src/xenia/gpu/ucode.h` (instruction layouts and opcodes),
`shader_translator.cc` (parsing: `AnalyzeUcode` l.49, control flow l.712, exec l.911, fetch results l.966,
ALU operands l.1210), `shader_translator_disasm.cc` (text form), `spirv_shader_translator_alu.cc` and
`_fetch.cc` (exact semantics of each opcode).

## 1. Crate and tool

- `crates/xenos`: no Vulkan, no I/O. Container and CTAB parser, microcode decoder, disassembler, GLSL
  emitter, SPIR-V through `naga` (GLSL front end, SPIR-V back end; pure Rust, no host tool).
- `recomp-cli <xex> --shaders <dir>`: scans the image for containers, writes for each shader `S<n>.txt`
  (container summary, CTAB, disassembly), `S<n>.glsl`, `S<n>.spv` and `S<n>.meta` (§5). `S<n>` is the
  index by container address, as in `bootanim.md`. Output lives in `cache/`, never in the repository.

## 2. Container

Magic `0x102A1101` (VS) / `0x102A1100` (PS), big-endian, followed by a D3D9-style constant table (`CTAB`)
and the microcode. Learnt from the bytes of the 17 shaders and from `CreateVertexShader` `0x98028120` /
`CreatePixelShader` `0x98027F38` (they copy `w1` header bytes into the shader object, then `w2` bytes of
microcode into GPU memory) and the bind code `0x98027748`. Implemented in `crates/xenos/src/container.rs`.

Header, 9 words (`w0` at the container address; offsets in bytes from it):

| word | field |
|---|---|
| w0 | magic |
| w1 | `ucode_offset`: start of the literal constants + microcode; everything before is the "header part" |
| w2 | `data_size`: literal block + microcode, in bytes. Container size = `w1 + w2` (padded to 8 bytes in the module) |
| w3 | 0 in all 17 (not understood) |
| w4 | `0x24`: offset of the CTAB chunk (always right after the header) |
| w5 | offset of the state block, 0 if none (present in 5 of the 11 PS, none in VS) |
| w6 | offset of the info block = end of the chunks |
| w7, w8 | 0 in all 17 (the VS setup at `0x98028028` reads a second pair of fields from here when bit 5 of the magic is set; never the case) |

- CTAB chunk at `w4`: a length word (`0x24`: bytes that follow), then the D3D9 table (§ CTAB below). Its internal
  offsets are relative to the start of the table (its `Size` word, `0x28` from the container start).
- State block at `w5` (PS only): `u64 mask`, `u64 flags`, `u32 size`, then `size` bytes of records
  `[u16 offset, u16 count, count words]`; at bind time D3D ANDs `mask` out of its dirty bits and copies the records
  into the device state at `dev+0x480+offset` (the sampler fetch-constant bits). Not needed to translate.
- Info block at `w6`, up to `w1`, words:
  - `[0]` byte size of the **literal constants** stored at `w1` before the microcode (0 or 0x40: 4 float4);
    `[1]` byte size of the microcode; `[0] + [1] == w2`. Literals are float4s; the shaders read them as the
    **last** float constants (4 literals give `c252..c255`: `c253..c255` match the values the code uses). Inferred.
  - `[2]` PS: `0x10000000 | (max temp register index << 8)`; VS: `0x10000 | (max temp register index) |
    ((interpolators exported - 1) << 20)`. So the GPR count is `max index + 1`. Inferred, matches all 17.
  - `[5]` interpolator linkage shared by a VS and the PS it is used with: bits 0..4 and 5..9 = interpolator
    count, bits 10.. = total interpolator components. Equal for the pairs S0/S1/S4/S7/S8/S11/S12 (`0x821`),
    S5/S6 (`0x1442`), S9/S10 (`0x2c84`), S13/S14 (`0xc21`), S15/S16 (`0x1021`). Inferred.
  - PS `[6]` = interpolator mask (`(1<<n)-1`) in both halves. VS `[7]` = vertex fetch count, `[8]` = export count,
    followed by one word per `vfetch` (low 12 bits = instruction address, bits 12..15 = `D3DDECLUSAGE`-like
    index: 0 position, 3 normal, 5 texcoord), a word `0x?050`, interpolator linkage words (`0x?1151`...), then
    one word per exporting ALU instruction (low 12 bits = address). D3D copies each listed `vfetch` (12 bytes)
    into its own state to patch it at draw time. Partly understood; none of it is needed to translate.
- Literal constants at `w1`, then the microcode (`w2 - [0]` bytes, whole 12-byte triplets, the last one may be
  padding). Microcode words are big-endian in the file; the values read that way are the Xenia bit layouts.
- **No register count field of its own** (see `[2]`), no vertex fetch or interpolator *format* description:
  the `vfetch` instructions in the container have **format, stride and offset all zero** (every `vfetch` of the
  17 is `vfetch_full rN, r0.x, vf95` with no `DataFormat`): D3D patches them from the vertex declaration at
  draw time. The attribute formats must come from the draw (vertex declaration / fetch constant), not the shader.

CTAB: the D3D9 `D3DXSHADER_CONSTANTTABLE` (creator string, target, constant entries with name, register
set, register index, count, type info), big-endian. It gives the names checked by the oracle.

## 3. Microcode

Xenos: control-flow instructions (3 words for 2 instructions) at the start, then ALU and fetch instructions
(3 words each) in the exec clauses they point to. The decoder covers everything `ucode.h` defines; the
disassembler prints every instruction in the style of `shader_translator_disasm.cc`, with constant
operands annotated by their CTAB name (`c4 /* WorldViewProj[0] */`). An undecodable word is an error, never
skipped.

## 4. Translation to GLSL 450

One GLSL function per shader, straight from the microcode, then `naga` to SPIR-V.
- **State**: `vec4 r[N]` (N from the container or the highest register used), predicate `bool p0`, address
  register `int a0`, loop counter. Vector and scalar ALU halves of one instruction read their sources
  before either writes (`ps` = previous scalar result).
- **Float constants**: one uniform block per stage, `vec4 c[256]`, VS and PS apart (D3D shadows them at
  `dev+0x780` and `dev+0x1780`, 256 each). Bool and loop constants: a second small block. Binding numbers
  are fixed by stage (§5) so step 5.4 needs no reflection.
- **Vertex fetch** (`vfetch`): each distinct (fetch constant, dword offset, format) becomes a vertex input
  `layout(location = k) in`; the format conversion (normalised, signed, 16/32-bit) follows
  `_fetch.cc`. `.meta` lists the attributes so step 5.4 builds the Vulkan vertex input from it.
- **Texture fetch** (`tfetch`): fetch constant `t` → combined image sampler at binding `16 + t`. 1D/2D/3D/
  cube by the instruction's dimension; LOD bias, offsets and gradients as `_fetch.cc` does them. Fetch
  constants that only `getTextureWeights`/`getGradients` read are handled the same way or rejected.
- **Exports**: VS position → `gl_Position` (raw: the viewport transform, the half-pixel offset and the Y
  flip are step 5.4's, through a uniform), interpolators 0..15 → `layout(location = i) out vec4`, point
  size if written. PS colours 0..3 → `layout(location = i) out vec4`, depth → `gl_FragDepth`.
- **Control flow**: exec / exec-end, conditional exec on a bool constant or on the predicate (`if`),
  predicated ALU/fetch instructions, `kill`. Loops, calls and jumps: translated only if one of the 17
  shaders uses them; otherwise an explicit "unsupported" error.
- **ALU semantics**: each opcode as in `spirv_shader_translator_alu.cc`, including the Xenos rules a naive
  translation gets wrong: `mul`/`dp`/`mad` treat `0 * x` as 0 even for infinite or NaN `x` (the "legacy"
  multiply of D3D9), `rcp`/`rsq` clamping variants, `max`/`min` NaN handling, `setp_*` and `kill_*`,
  `frc`/`trunc`/`floor`, `exp`/`log` base 2, the scalar `*_prev` forms. An opcode not used by the 17
  shaders may stay unimplemented, with an explicit error.

## 5. Metadata (`S<n>.meta`)

Plain text, one fact per line: stage; register count; float constants used (register, CTAB name); bool
and loop constants used; vertex attributes (location, fetch constant, dword offset, format, stride if the
instruction gives it); samplers (binding, fetch constant, dimension, CTAB name); exports. Bindings: VS
float constants set 0 binding 0, PS float constants set 0 binding 1, bool/loop constants binding 2,
samplers set 0 binding `16 + fetch constant`.

## 6. Validation

- Unit tests on hand-built microcode words (decode, disassembly text, GLSL of small cases).
- `--ignored` test on the real XEX (skipped when absent): 17 containers found at the addresses of
  `bootanim.md`, all parsed, 0 undecodable word, all 17 GLSL sources compiled by `naga`, and `spirv-val`
  (when installed) accepts all 17 `.spv`.
- **Oracle, by hand (Opus)**: each disassembly read against its CTAB names and its use in the frame
  (S0 a quad VS, S2 a mesh VS with a matrix in `c0..c3`, S11/S12 blur taps, S8 a fade); findings recorded
  below. Then step 5.4's frames.

## 7. Findings

Hand check of the 17 disassemblies (2026-11-28), against the CTAB names and the frame:
- Decoding matches `ucode.h` field for field (ALU words 0/1/2, relative swizzles `((s >> 2k) + k) & 3`,
  fetch destination swizzles). Only exec / exece / alloc / cnop control flow, only `vfetch_full` and
  `tfetch2D`; no loop, jump, call, predicate or kill.
- The compiler permutes components freely: `dp4 oPos.x, r1.wzxy, c0.wzxy` (same permutation on both
  operands of a dot product), chains of `mad r0.xyz, rN.xzyy, ..., r0.xyzz` in S8 and S11 where the y/z
  swap alternates from one instruction to the next and cancels out at the export. A translation must
  apply every swizzle literally; none may be "simplified".
- Roles confirmed: S0/S2 `mWorldViewProj` in `c0..c3` (S0 also passes a uv to `o0`), S1 `Tex * Clr`, S3 a
  solid `MatClr`, S11 a 9-tap horizontal blur (`r0.x + Ofsts0/1/2`, weights `Wghts0/1/2`), S8 the fade
  composite of `ScrTex` and `GlwTex1..6` with a literal Xbox green `(0.69, 0.94, 0.22)` in `c255`, S5
  light-space projection (`cndeq` forces `w = 1` with the literals) and `N.L * 0.5` into `o1.x`.
- Vertex formats are not in the shaders: every `vfetch_full` names `vf95` with format, stride and offset 0,
  and D3D patches them at draw time from the vertex declaration (patch list in the info block).
