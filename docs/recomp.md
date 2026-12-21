# Recompiler design

How a XEX2 module (game, `xam.xex`, dashboard) becomes native x86-64 code. Guest code is translated
ahead of time; nothing is interpreted. Static analysis can miss code that a title only reaches through a
pointer. The rule (2026-12-21) is that everything runs natively, and that what was not converted ahead of
time is converted when the title needs it, then kept. That second part is not designed or written yet:
this document describes the ahead-of-time pass.
Reference studied: XenonRecomp (MIT, hedge-dev, used by Unleashed Recompiled), itself built on Xenia's
PPC frontend (BSD-3-Clause). We follow their proven choices where they fit and say where we differ.

## 1. Pipeline

```
XEX2 ──xex──▶ PE image + imports ──recomp::analyse──▶ functions, CFGs, jump tables
     ──recomp::codegen──▶ C sources ──clang -O2──▶ objects ──link──▶ native binary + runtime (Rust)
```

- `crates/recomp`: library. `analyse` (function discovery, CFG, jump tables, imports) and
  `codegen` (C emission). Input: an image (`xex::Xex::extract_image` + `parse_pe`) and an optional
  per-module TOML config (manual function bounds, jump tables, replacements, skipped data).
- `tools/recomp`: CLI. `recomp <module.xex> --out <dir> [--config <toml>] [--report]`. `--report`
  prints statistics only (functions, unresolved branches, unknown instructions) and writes no code.
- `crates/runtime`: Rust runtime (guest memory, context, indirect-call table, threads, guest calls)
  and the C header `crates/runtime/include/ppc.h` shared by all generated code.
- Generated output lives outside the repository (user data): `<out>/<module>/`.

## 2. Target: C compiled by clang

Decided: emit C17 with clang extensions and compile it with clang (`-O2`, `-fno-strict-aliasing`).

| Option | For | Against |
|---|---|---|
| **C + clang** | `goto` maps branches 1:1; `musttail` gives real tail calls; vector intrinsics; readable, diffable, debuggable output (gdb on generated source); proven at scale by XenonRecomp | needs clang at recompile time |
| Rust source | one language | no `goto` (loop/match state machines), very slow rustc on millions of generated lines |
| Cranelift IR | in-process, fast compile | weaker optimiser, we write our own object/link step, no readable output |
| LLVM IR (inkwell) | best optimiser control | heavy, version-locked dependency; output not readable |

Checked (clang 23): `__attribute__((musttail)) return g(c);` inside a `void` C function compiles without
warning under `-Wall -Wextra`, and a conditional tail call becomes a direct `je g`.

Recompiling is done once per module (cached by image SHA-1). Output is split into files of a few
hundred functions so clang runs in parallel; the number of jobs is bounded by memory (host limit 14 GB).

## 3. Guest state

One `PPCContext` per guest thread, passed as the only argument of every recompiled function:

```c
typedef void PPCFunc(PPCContext *restrict c);
```

| State | Representation | Notes |
|---|---|---|
| r0–r31 | `uint64_t r[32]` | Xenon is 64-bit (code runs in 32-bit address mode but uses `ld`, `rldicl`, 64-bit compares) |
| f0–f31 | `double f[32]` | singles are stored as doubles, as on hardware |
| v0–v127 | `PPCVec v[128]`, 16-byte aligned | layout in §5 |
| CR | `uint8_t cr[32]`, one byte per bit | `mfcr`/`mtcrf` pack/unpack; per-bit storage lets clang drop dead flags |
| XER | `uint8_t ca, ov, so` | only `ca` is common |
| LR, CTR | `uint64_t lr, ctr` | LR semantics in §6 |
| FPSCR | `uint32_t fpscr` | rounding mode and enables; see §7 |
| VSCR | `uint8_t sat, nj` | NJ is always 1 on Xenon |
| reservation | `uint32_t res_addr; uint64_t res_val` | `lwarx`/`stwcx.` (§8) |
| MSR | `uint64_t msr` | only read/written through runtime calls |

Phase 1 keeps every register in the context. Clang already keeps context fields in host registers
between calls and stores thanks to `restrict`. Turning volatile/non-argument registers and CR/XER/CTR
into C locals (XenonRecomp's `*_as_local`) is a later, measured optimisation, valid only under the ABI.

`r13` points to the thread's guest PCR block (built by the kernel layer); `r1` is a guest stack in
guest memory.

## 4. Guest memory

- One 4 GiB host reservation at the fixed address `GUEST_BASE = 0x1_0000_0000`
  (`mmap(PROT_NONE, MAP_FIXED_NOREPLACE | MAP_NORESERVE)`), committed by the kernel layer as the guest
  allocates. A fixed constant base saves a register and lets clang fold `GUEST_BASE + imm`.
- Effective addresses are truncated to 32 bits: `MEM(ea) = (uint8_t *)GUEST_BASE + (uint32_t)ea`.
- The 360 maps the same 512 MB of physical memory several times (`0xA0000000`, `0xC0000000`,
  `0xE0000000` with different page sizes). The runtime backs physical memory with one `memfd` mapped at
  each view, so aliases are coherent with no translation in generated code.
- Big-endian: registers hold host-endian values; every load/store byte-swaps
  (`__builtin_bswap16/32/64`). Accesses go through `volatile` pointers, as in XenonRecomp: other guest
  threads (and the kernel layer) may write the same memory, and spin loops must not be hoisted.
  Unaligned accesses are allowed (x86 handles them).
- MMIO (GPU registers at `0x7FC80000`, etc.) is not emulated: the Direct3D layer is replaced
  (`crates/sigs`). Stray MMIO accesses fault into a runtime handler that logs the guest address.

## 5. Vectors

A guest vector register is stored **fully byte-reversed** in an `__m128` (host byte `15 - i` = guest
byte `i`). A load is one `pshufb` of the 16 bytes, whatever the element width, and big-endian element
`k` of width `w` sits at host lane `16/w - 1 - k`. Byte-level operations (`vperm`, `vsldoi`, `lvsl`,
`lvsr`, `lvlx`, `lvrx`) translate their byte indices with `15 - i`. This is XenonRecomp's choice; it
beats per-element swapping, which breaks byte and halfword element order.

Baseline host ISA: `x86-64-v2` (SSE4.2); `-march` is a build option (`ppc.h` needs at least v2, so a
build without `-march=x86-64-v2` fails on the first vector helper; `-fsyntax-only` does not notice).

Implemented (`crates/recomp/src/codegen/vmx.rs`; helpers `ppc_v*` in `ppc.h`, `PPCVec` gained an `__m128i i`
member next to `m`). Every instruction is one statement `c->v[d].i = ppc_vxxx(c->v[a].i, ...)` (`.m` for
floats), all VMX and VMX128 opcodes of the decoder are covered (dash, xam, bootanim and Far Cry 3 report
zero `rt_unimplemented`).

- Lane-wise operations (add, sub, min, max, compare, shifts and rotates by element, multiply-add) use
  clang vector extensions and do not care about the layout. A host `unsigned __int128` is the guest value
  read as a big-endian number, which makes `vsl`, `vsr`, `vslo`, `vsro` plain shifts; `vsldoi` is `palignr`.
- Cross-lane operations translate indices: `vmrgh*(a, b)` is `unpackhi(b, a)`, the packs are
  `pack(b, a)` (a's elements come first in guest order, last in host order), the unpacks take the upper
  host half for "high", the even multiplies read the host *odd* elements, `vperm` is two `pshufb` with
  the control xor 15, splats and `vpermwi128` use `3 - k`, `vrlimi128` is a rotate then `blendps`.
- `lvx` family loads the 16 aligned bytes and `pshufb`s them; `lvebx`/`lvehx`/`lvewx` load the whole
  quadword (the element lands in its lane, the rest is unspecified); `stvebx`/`stvehx`/`stvewx` store the
  element selected by `ea & 15`. `lvlx`/`lvrx` are one `pshufb` whose mask comes from `ea & 15`; `lvrx` at
  an aligned address returns zero and does not touch memory (Xenia's test relies on it); `stvlx`/`stvrx`
  are byte loops.
- VMX128 forms whose destination is also a source: `vsel128` (selector `vD`), `vmaddfp128`
  (`vA*vB + vD`), `vmaddcfp128` (`vA*vD + vB`), `vnmsubfp128` (`-(vA*vB - vD)`), as in Xenia.
  `vupkhsb128`/`vupklsb128` with `0x60` in the unused vA field are the halfword unpacks (as in XenonRecomp).
- `vpkd3d128`/`vupkd3d128`: D3DCOLOR, SHORT_2, 2_10_10_10, FLOAT16_2, SHORT_4, FLOAT16_4 (the Xenia
  tests) and 4_20_20_20 (written from Xenia's x64 emitter, untested). Components are floats biased by 3.0
  (`0x40400000 + n`); packing clamps with `maxps`/`minps` (NaN gives the lower bound), halves are
  rounded toward zero, unpacking the most negative value gives a quiet NaN.
- `mfvscr`/`mtvscr` keep NJ and SAT in the context; the saturating instructions do not set SAT, and
  NJ = 0 is stored but not acted on (the host always flushes).

## 6. Control flow

Each guest function becomes one C function `f_XXXXXXXX` (hex address); each branch target inside it
gets a label `L_XXXXXXXX`.

| Guest | C |
|---|---|
| `b` / `bc` inside the function | `goto L_target;` (under `if` for `bc`) |
| `b` / `bc` to another function | `__attribute__((musttail)) return f_target(c);` |
| `bl` | `c->lr = next; f_target(c);` |
| `blr` (and conditional forms) | `return;` |
| `bctr` with a resolved jump table | `switch` on the CTR target address, `goto` per case (section 10) |
| `bctr` otherwise | indirect tail call through the table |
| `bctrl`, `blrl` | `c->lr = next;` indirect call through the table |
| `bdnz`/`bdz` forms | `if (--c->ctr != 0) goto …` (CTR compared on 32 bits in 32-bit mode) |

LR is written on every call (cheap, keeps `mflr` meaningful for code that reads it) but `blr` always
means "return": the host stack holds the real return addresses. `mtlr rX; blr` with an `rX` that is not a
saved LR is a computed jump; the analyser reports it.

**Indirect calls.** The runtime holds `PPCFunc *table[(code_end - code_base) / 4]` per module (dash:
2 M slots, 16 MB of `.bss`), filled at start-up from a generated list of `(address, function)` pairs.
`rt_call_indirect(c, addr)` looks up any loaded module's table; an empty slot calls
`rt_missing_function`, which prints the guest address and aborts. Each such address goes into the module
config as an extra entry point: the feedback loop for discovery.

**Replacements.** The config (and later `crates/sigs`) maps addresses to native symbols. Codegen then
calls the native symbol instead of `f_X` and skips the guest body. This is how Direct3D, `setjmp`,
`memcpy`-like hot paths and the kernel's own helpers get replaced.

**Calls from the host into the guest** (thread start, callbacks, DPCs): `rt_guest_call(c, addr)` sets
the argument registers and calls through the table.

## 7. Floating point

- FPU: denormals kept (MXCSR FTZ/DAZ off); rounding mode follows FPSCR[RN] (updated on
  `mtfsf`/`mtfsfi`/`mtfsb*`).
- VMX: Xenon always flushes denormals (NJ=1): FTZ+DAZ on, and VMX floating point always rounds to nearest.
  Generated code tracks the current MXCSR mode per function and switches only on FPU↔VMX transitions
  (`ppc_mxcsr_vmx()` writes `0x9FC0`: FTZ, DAZ, round to nearest, exceptions masked; `ppc_mxcsr_fpu(c)`
  writes `0x1F80` with the rounding mode of FPSCR[RN]). The emitter state is Unknown / Fpu / Vmx. It is
  Unknown at function entry, at every label (any predecessor may have left another mode: no dataflow),
  after any call (`bl`, `bctrl`, `blrl`, conditional or not), after `sc`, traps and the MSR instructions,
  and after `mtfsf`/`mtfsfi`/`mtfsb*` (the rounding mode changed). A switch is emitted only when an
  instruction needs a mode the state does not already guarantee: VMX floating point (arithmetic,
  compares, `vrfi*`, estimates, int/float conversions, `vmsum*`) needs Vmx; FPU arithmetic, compares,
  conversions, `frsp`, `lfs*` and `stfs*` (single/double conversion) need Fpu; integer VMX, `fmr`, `fneg`,
  `fabs`, `lfd`, `stfd` need nothing. So an FPU-only function costs one `ldmxcsr` at its first FPU
  instruction and one after each call. Cheaper alternative if it ever shows in profiles: make "FPU mode at
  function entry and return" a convention, so that only VMX regions pay.
  Doubt: LLVM does not model MXCSR as a dependency of pure vector arithmetic; the oracle passes at
  `-O1`/`-O2`, but nothing prevents a future pass from moving an add across `ldmxcsr`
  (`#pragma STDC FENV_ACCESS ON` would, at a cost).
- Single-precision ops compute in double and round to float: exact for add/sub/mul/div/sqrt (double has
  more than 2p+2 bits); `fmadds` may double-round in rare cases (accepted, noted).
- Conversions (`fctiw`, `fctiwz`, `fctid`, `vctsxs`…) saturate as PowerPC does (NaN → `0x80000000`),
  not as `cvttsd2si`.
- Estimates (`fres`, `frsqrte`, `vrefp`, `vrsqrtefp`): exact results at first; bit-exact Xenon tables
  only if a title depends on them. `vexptefp`/`vlogefp` call `exp2f`/`log2f`.
- VMX specifics: `vmaddfp`/`vnmsubfp` round twice (product to single, then the sum): Xenia's test
  (`1.1 * 1.1 + 1.1` expects `0x4013D70A`) rules out a fused operation. `vctsxs`/`vctuxs` scale, round
  toward zero and saturate; NaN gives 0 (AltiVec; the scalar `fctiw` gives `0x80000000`). `vmaxfp`/`vminfp`
  are `maxps`/`minps`: with a NaN the second operand wins and `max(+0, -0)` depends on the order, where
  AltiVec returns the NaN and `+0` (not exercised by any test). `vcmpbfp` follows the architecture (a NaN sets
  both bits). `vmsum3fp128`/`vmsum4fp128` use `dpps`: the order of the additions is the host's, which may
  differ from the Xenon's in the last bit (the Xenia tests use exact values).
- FPSCR: only RN is acted on (`fesetround` on `mtfsf`/`mtfsfi`/`mtfsb*`); FPRF and the exception bits
  are not computed, so `mffs` and the CR1 copy of record forms read what was written. Generated code
  relies on `-fno-math-errno`; `-frounding-math` is needed for the guest rounding mode to reach constant
  folded code.

## 8. Memory ordering and atomics

x86 is TSO, stronger than PowerPC: `lwsync`/`eieio` → compiler barrier; `sync` → `mfence`.
`lwarx`/`ldarx` record address and value; `stwcx.`/`stdcx.` do a compare-exchange against the recorded
value and set `cr0.eq` from its success (ABA-tolerant approximation used by Xenia and XenonRecomp).

## 9. Function discovery

1. **Seeds**: entry point, exports, `.pdata` begin addresses, `bl` targets from a linear sweep of
   `.text`, code addresses found in data (aligned words of `.rdata`/`.data` pointing into `.text`: vtables,
   callbacks) and in code (`lis`+`addi`/`ori` pairs), and config extras. A seed is kept only if its first
   instructions decode.

   Implemented as a second phase after the first fixed point: a data or code-pair candidate is dropped when
   it lies strictly inside a `.pdata` range or inside a body already walked (jump table entries, labels),
   then the survivors are walked and the filter repeated. Exports come from the export address table (`.edata`
   is not scanned). Measured on dash.xex: 32656 functions before, 37999 after (exports 117, data words 4304
   and `lis`/`addi` pairs 544 only found that way; no new function starts inside another body); xam.xex 16825
   to 19232; Far Cry 3 136489 to 159481 (no exports). Most are small leaf virtual methods (getters).
2. **Range** of a function: `[begin, begin + length)` from its `.pdata` entry (packed: prolog length 8 bits,
   function length 22 bits in words); without `.pdata` (leaves), `[entry, next seed)`.
3. **Body**: blocks reachable from the entry. A branch to a target inside the range is internal; outside,
   it is a tail call and the target becomes a seed. Iterate to a fixed point (new seeds shrink ranges).
   Bodies may overlap (shared tails are duplicated), so a branch into the middle of another function needs
   no splitting.
4. **Register save/restore helpers** (`__savegprlr_14`…`__restvmx_64`): found by byte pattern (README of
   XenonRecomp lists them). Every register count is a separate entry falling through to the next; the
   generic rules above handle them as ordinary functions.
5. **Data in `.text`**: padding words `0x00000000` and known non-code ranges (config) end a block.
   An undecodable word inside a reachable block is an error in `--report`.

## 10. Jump tables

Implemented in `crates/recomp/src/jumptable.rs`. At each unconditional `bctr`, a backward symbolic
evaluation over the straight-line instructions before it (at most 64, stopping after a jump, return or call;
not exact sequence matching) rebuilds CTR as an expression of one index register: `lis`/`addi`/`ori`
constants, `mr`, `add`, `rlwinm` (so `slwi`), and `lwz`/`lhz`/`lbz`/`lwzx`/`lhzx`/`lbzx` loads from the image.
The index register is the one of a preceding `cmplwi`/`cmpwi rI, N` whose guarding branch (`bgt` or `bge`,
`bc` or `bclr`, i.e. `bgtlr`, on the same CR field, else a branch right after the compare) leaves for the
default case; a copy of `rI` made before the compare counts as `rI`. The expression is then evaluated for
every index below the bound, which covers absolute entries (`lwzx`) and offset entries (`lbzx`/`lhzx`, shift,
`add` of a code base) alike. A table is accepted only if every entry is an aligned, decodable address inside
the function (internal label) or a plausible function start (tail call); otherwise the `bctr` stays unresolved.

Codegen emits `switch ((uint32_t)c->ctr)` on the *target address*, not on the index: the index register may
be dead or overwritten by the table load, and the entries are exactly what the switch needs. Each distinct
target is a `case` that `goto`s its label (or tail-calls a function); `default` calls `rt_call_indirect`, so a
wrong or short table degrades to a slow path instead of a wrong jump. The entries go in `Function::tables`
(and their targets into the function body or the seeds). Unresolved `bctr`s are listed by `--report` and
compile to `rt_call_indirect(c, ctr); return;`.

Measured (`recomp --report`, before: unresolved `bctr` with no table support; after: resolved / unresolved,
with the larger function set of section 9 step 1):

| module | before | after |
|---|---|---|
| dash.xex | 459 unresolved | 169 tables (3355 entries), 1278 unresolved |
| xam.xex | 195 unresolved | 103 tables (2493 entries), 298 unresolved |
| Far Cry 3 | 808 unresolved | 367 tables (9681 entries), 2071 unresolved |

The unresolved ones are almost all calls through a vtable or function pointer (`lwz r11, off(r11); mtctr; bctr`,
virtual-call thunks, runtime-filled pointers in `.data`), which are indirect tail calls by nature and not jump
tables: 1 (dash), 2 (xam) and 60 (Far Cry 3) of them index a table with `lwzx` but have no bound check in
sight (state machines dispatching through a stride-24 table of function pointers); they stay indirect.
The bound must be in the same straight-line window; a table whose check sits in another block is not found.

## 11. Imports and modules

Each import record address points to a word `type << 24 | library << 16 | ordinal` in the image
(`Image::imports`). Type 0 is a variable slot; type 1 is a 16-byte function thunk (`.long`, `.long`,
`mtctr r11`, `bctr`) that the console loader patches. A function import is a pair (slot, thunk); a variable
import is a slot only. The import blocks of a library list slots and thunks alternately; pairs are matched by
(library, ordinal).

Checked on dash.xex 17559: the header's third word counts the *names*, not the libraries; the libraries
follow the name table up to the header's total size. dash.xex has 2 names and 3 libraries: two `xam.xex`
blocks (`name_index` 0, same id, 623 + 421 records: 522 functions, slot in one block and thunk in the other)
and one `xboxkrnl.exe` block (584 records: 284 functions, 16 variables). Every record word carries the
library byte of its block's name. (Far Cry 3 imports both `xam.xex` and `xboxkrnl.exe`.) dash has 806 thunks
and 822 slots; xam.xex 443 and 463 (the 20 extra slots are variable imports).

Thunk addresses are not code of the module: discovery rejects every seed inside a 16-byte thunk record
(otherwise its `mtctr`/`bctr` tail became a fake function).

Resolution per thunk, emitted in `imports.c` as `f_<thunk>`; the first available wins at run time:
1. a native implementation `<lib>_<ordinal>` in the kernel layer (`xboxkrnl_00cf`, `xam_0885`: library stem,
   ordinal in 4 hex digits), declared `extern PPCFunc ... __attribute__((weak))` and tested for non-null;
2. otherwise, if the library is a recompiled module, its export `export_<lib>_<ordinal>` (also weak). A
   module defines these in `exports.c`, one wrapper `export_<module>_<ordinal>` calling `f_<address>` per
   export of its export table (`xex2::parse_exports`; ordinal = first ordinal + index). The module name is the
   PE name stem (`dash`) or `--module <name>` (`xam` for xam.xex, whose PE name is `xamc.dll`);
3. otherwise `rt_import_missing(c, "<library>", <ordinal>)` (declared in `ppc.h`), which logs and aborts.

Weak references keep every module linkable on its own; the kernel layer and the module exports only have to
define the symbols they provide. Checked: `imports.c` links with a stub `rt_import_missing` and a call to a
thunk reports `xam.xex` ordinal `0x210`.

Variable slots and function slots are listed in `imports.c` as `<module>_import_slots[]`, an array of
`PPCImportSlot { slot, thunk, library, ordinal }` ending with a zero entry. The runtime fills each slot with
the guest address of `f_<thunk>` when `thunk` is not 0 (code that loads the slot and calls through it ends up in
the same place as `bl thunk`), and with the address of a runtime-owned object otherwise.

The indirect call table input is `<module>_function_table[]` in `function_table.c`: `PPCFuncEntry { addr, fn }`
pairs for every recompiled function and every import thunk, ending with a zero entry; `rt_call_indirect` is
declared in `ppc.h`.

## 12. System instructions

| Instruction | Translation |
|---|---|
| `dcbz`, `dcbz128` | zero 32 / 128 aligned bytes (used by `memset`) |
| `dcbt`, `dcbtst`, `dcbf`, `dcbst`, `icbi`, `db16cyc`, `or rN,rN,rN` hints | nothing |
| `mftb` | host monotonic clock scaled to the 360 timebase (49.875 MHz) |
| `tw`, `twi`, `td`, `tdi` | `rt_trap(c, addr, kind)` (`twi 31,r0,22` is a debug break) |
| `sc` | `rt_syscall(c, addr)` |
| `mfmsr`, `mtmsr(d)`, other privileged SPRs | `rt_privileged(c, addr, insn)` |

Titles run in user mode and the kernel is native (see Kernel), so privileged instructions should not
appear; the runtime call reports any that do.

## 13. setjmp, longjmp, exceptions

- `setjmp`/`longjmp` of the CRT are found in each module by their body (`crates/recomp/src/setjmp.rs`: a
  function that stores, or loads, f14-f31 at jmp_buf offsets 0..136 and r13-r31 at 152..296 through one base
  register; no addresses in config). Both stay recompiled; the generated code adds the host side:
  - a `bl setjmp` is expanded in the calling C function, whose frame lives as long as the guest `jmp_buf` is
    valid: the guest body fills the guest `jmp_buf` (r3 = 0), then host `setjmp` on a host buffer from
    `rt_setjmp_slot`, a table keyed by the guest `jmp_buf` address (guest stacks differ per thread, so keys
    do). A tail call (`b`) or conditional branch to setjmp aborts the generation. A function that expands a
    setjmp makes its tail calls plain calls, so the frame stays. All guest state lives in `PPCContext`, never
    in C locals across guest instructions, so nothing needs `volatile`.
  - `longjmp` is emitted as `f_<addr>_body` plus a wrapper `f_<addr>` (the name every call, tail call and
    indirect table entry uses): the guest body restores r1, r13-r31, f14-f31, v64-v127, LR and sets r3, then
    `rt_longjmp` resumes the C frame of the matching setjmp (no such buffer: fatal, with the address).
  - The host `longjmp` skips the C frames in between (generated functions, `rt_call_indirect`); none holds
    a destructor.
- Structured and C++ exceptions (`RtlRaiseException`, `.pdata` handlers, `__C_specific_handler`): not in
  phase 1. Plan: native unwinder in the kernel layer driven by `.pdata`, with host unwinding by
  `setjmp`-style landing points at each function that registers a handler. Decided when a target needs it.

## 14. Threads

Each guest thread is a host thread with its own `PPCContext`, guest stack and PCR. Guest atomics follow
§8; the kernel layer implements waits, events and critical sections natively.

## 15. Validation

- **Instruction oracle**: Xenia's PPC instruction tests (`src/xenia/cpu/ppc/testing/instr_*.s`, with
  `REGISTER_IN`/`REGISTER_OUT`/`MEMORY_IN`/`MEMORY_OUT` annotations, BSD-3-Clause), fetched by a script, not
  committed. Each `test_*` label is assembled (llvm-mc for standard PowerPC and VMX; the VMX128 mnemonics
  and `lvlx`/`lvrx`/`stvlx`/`stvrx`, which llvm-mc does not know, through our own encoder),
  recompiled as one function, run from its input state and compared with its expected state. Vector
  registers (`REGISTER_IN`/`OUT v3 [w0, w1, w2, w3]`, four big-endian words) are supported. Tests that
  llvm-mc rejects are listed as skipped (one remains: `test_addic_3_constant`, whose source has
  `li r4, 0xFFFFFFFF`, out of range for llvm-mc). Current result: 1480 pass, 0 fail, 1 skip. Run it with:

  ```text
  tools/xenia-tests/fetch.sh                      # sparse clone into target/xenia-tests (gitignored)
  cargo test -q -p recomp --test xenia -- --ignored --nocapture
  ```

  `XENIA_TESTS=<dir>` selects another clone, `XENIA_FILTER=<text>` restricts the run to matching files.
  Needs `llvm-mc`, `ld.lld`, `llvm-nm`, `llvm-objcopy` and `clang`. The code is linked at `0x7FFF0000` (so
  `lis rX, label@h` relocations fit) and, for files with jump tables, the image is mapped in guest memory
  because the table is read by `lwzx`. Conventions settled by these tests (Xenia's
  behaviour, which XenonRecomp shares): CR0 of record forms looks at the low 32 bits (`andis.` giving
  `0xCAFE0000` sets LT); XER[CA] is the carry out of the low 32 bits even for 64-bit results (`addic` of
  `0xFFFFFFFF` + 1 gives `0x1_0000_0000` with CA = 1); `mulhw` and `fctiw(z)` results are sign-extended
  from 32 bits; `fctid(z)` saturates (+max for +inf and overflow, min for -inf and NaN). Xenia has no
  `dcbz` test: it stays 32 bytes (`dcbz128`: 128). The `frsqrte` tests are disabled upstream.
- **VMX128 encoder** (`encode_unknown` in `crates/recomp/tests/xenia.rs`): the base word of each opcode is
  found by asking the decoder (the smallest word of primary opcode 4, 5, 6 or 31 that decodes to it), the
  operand fields are placed according to the operand shape the decoder gives it (vD/vA/vB with their extra
  high bits, `vperm128` vC, `vsldoi128` sh, the `vpermwi128` split immediate, `vrlimi128`/`vpkd3d128`
  imm + z, the Rc bit 6 of the compares), and every word is decoded again and compared with the
  requested opcode. The source line is replaced by `.long 0x...` before llvm-mc.
- **Vector model** (`crates/recomp/tests/vmx.rs`, `vmx_ref.c`): Xenia only tests a part of the VMX set
  (no multiply even/odd, `vmsum*`, `vsum*`, most compares, `vsl`/`vsr`/`vsldoi` beyond a few cases...). The
  helpers of `ppc.h` are therefore also compared, on random and edge-case inputs, with a scalar model
  written in guest terms (big-endian element numbering): merges, packs, unpacks, multiplies, sums,
  averages, saturating arithmetic, shifts, `vperm`, `vsldoi`, splats, `vpermwi128`, `vrlimi128`, `lvlx`,
  `lvrx`, `lvsl`, `lvsr` and the stores. Not covered by either: float-lane operations other than Xenia's
  cases, 4_20_20_20 packing and `vupkhsh128`/`vupklsh128`.
- **Function level**: hand-checked leaf functions of dash.xex first (C harness: prepare context and
  memory, call `f_X`, compare).
- **Module level**: `recomp --report` on dash.xex and xam.xex with zero unknown instructions and the list
  of unresolved branches; then running the dashboard against the kernel layer.

## 16. Steps

1. `crates/recomp` analysis (§9 without data-pointer seeds) + `--report` on dash/xam; codegen of integer
   ALU, loads/stores, compares and branches; `ppc.h`; one dash leaf function recompiled and checked by a
   C harness.
2. Xenia instruction tests as the oracle; full integer + FPU coverage.
3. Jump tables, data-pointer seeds, imports and indirect table; whole of dash.xex compiles (done: sections 9-11).
4. VMX/VMX128; MXCSR tracking (done: sections 5, 7 and 15).
5. Runtime: memory, threads, guest calls; then the kernel layer (`crates/kernel`).

## Kernel

Decided (2026-11-28): `xboxkrnl` is not recompiled. It is rewritten natively in `crates/kernel`, export by
export (ordinal → Rust function), on top of Linux. Recompiling it would mean translating supervisor
code (MSR, MMU, hypervisor calls, interrupts, hardware registers) whose only meaning is to drive console
hardware that does not exist here: it would have to be emulated. Titles, `xam.xex` and the dashboard are
user-mode code and are recompiled; they only reach the kernel through its exports.
