# Recompiler design

How a XEX2 module (game, `xam.xex`, dashboard) becomes native x86-64 code. Static only: every
guest instruction is translated ahead of time; nothing is interpreted or JIT-compiled at run time.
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

Baseline host ISA: `x86-64-v2` (SSE4.2); `-march` is a build option.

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
- VMX: Xenon always flushes denormals (NJ=1): FTZ+DAZ on. Generated code tracks the current MXCSR mode
  per function (unknown after any call) and switches only on FPU↔VMX transitions, as XenonRecomp does.
- Single-precision ops compute in double and round to float: exact for add/sub/mul/div/sqrt (double has
  more than 2p+2 bits); `fmadds` may double-round in rare cases (accepted, noted).
- Conversions (`fctiw`, `fctiwz`, `fctid`, `vctsxs`…) saturate as PowerPC does (NaN → `0x80000000`),
  not as `cvttsd2si`.
- Estimates (`fres`, `frsqrte`, `vrefp`, `vrsqrtefp`): exact results at first; bit-exact Xenon tables
  only if a title depends on them.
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

Checked on dash.xex 17559: both import blocks have `name_index` 0 and the same id because both are
`xam.xex` (623 + 421 records): every record word carries library byte 0, and ordinals such as `0x885` and
`0xaf3` are far beyond `xboxkrnl` (≈ 0x340 ordinals). dash.xex imports nothing directly from the kernel;
the name table merely lists `xboxkrnl.exe` too. (Far Cry 3 imports both `xam.xex` and `xboxkrnl.exe`.)
dash has 522 thunks and 522 slots; xam.xex 443 and 463 (the 20 extra slots are variable imports).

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

- `setjmp`/`longjmp` (found by signature, address in config) are replacements: host `setjmp` stores a host
  `jmp_buf` plus a copy of the guest non-volatile state (r1, r2, r13–r31, f14–f31, v14–v31, v64–v127, CR,
  LR) in a side table keyed by the guest `jmp_buf` address; `longjmp` restores both.
- Structured and C++ exceptions (`RtlRaiseException`, `.pdata` handlers, `__C_specific_handler`): not in
  phase 1. Plan: native unwinder in the kernel layer driven by `.pdata`, with host unwinding by
  `setjmp`-style landing points at each function that registers a handler. Decided when a target needs it.

## 14. Threads

Each guest thread is a host thread with its own `PPCContext`, guest stack and PCR. Guest atomics follow
§8; the kernel layer implements waits, events and critical sections natively.

## 15. Validation

- **Instruction oracle**: Xenia's PPC instruction tests (`src/xenia/cpu/ppc/testing/instr_*.s`, with
  `REGISTER_IN`/`REGISTER_OUT`/`MEMORY_IN`/`MEMORY_OUT` annotations, BSD-3-Clause), fetched by a script, not
  committed. Each `test_*` label is assembled (llvm-mc for standard PowerPC; VMX128 through our own encoder
  later), recompiled as one function, run from its input state and compared with its expected state.
  Tests using vector registers, or that llvm-mc rejects, are listed as skipped. Run it with:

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
4. VMX/VMX128; MXCSR tracking.
5. Runtime: memory, threads, guest calls; then the kernel layer (`crates/kernel`).

## Kernel

Decided (2026-11-28): `xboxkrnl` is not recompiled. It is rewritten natively in `crates/kernel`, export by
export (ordinal → Rust function), on top of Linux. Recompiling it would mean translating supervisor
code (MSR, MMU, hypervisor calls, interrupts, hardware registers) whose only meaning is to drive console
hardware that does not exist here: it would have to be emulated. Titles, `xam.xex` and the dashboard are
user-mode code and are recompiled; they only reach the kernel through its exports.
