# First graphical milestone: the boot animation

Goal: `bootanim.xex` (update 17559, `bootanim.dll`, base `0x98000000`) recompiled and running natively,
the "Xbox 360 Startup Animation" drawn through Vulkan and its boot sound played, then `Start` returning.
Decided (2026-11-28): no GPU command emulation. The Direct3D code linked into the module is replaced
function by function with native Vulkan code; Xenos shaders are recompiled to SPIR-V ahead of time.

Facts below come from a read of the image (verified unless marked *inferred*).

## 1. The module

| Range | Functions | Content |
|---|---|---|
| `0x9800E000–0x98020EF0` | 132 | animation logic: scene, effects, shader creation, audio setup |
| `0x98020EF0–0x98021108` | 9 | heap, `operator new/delete`, `rand` |
| `0x98021108–0x98043000` | ~578 | Direct3D (public API ~291, internals ~287) |
| `0x98043000–0x9804A000` | ~167 | CRT, allocator, PIX capture (dead code) |
| `0x9804A000–0x98058000` | ~338 | audio engine (XAudio render-driver client, mixer, XMA contexts) |

- No entry point. Three exports (export table at `0x98058308`): **#1 `Start(r3 = module handle, r4 =
  flags)`** at `0x98020E60` runs the whole animation and returns when it ends; #2 `0x98020EC8` sets a
  stop/skip flag (`0x98077760` / `0x98077761`); #3 `0x98020ED8` posts a small bitmap overlay (*inferred*:
  status). `r4 & 0x8000` turns the display off without animating.
- Main loop `0x9800FDB0`: `Update(dt)` `0x9800EA10` then `Render` `0x9800FB30`, which ends in the D3D
  swap `0x980291F0`. Update returns false after the timeline ends (constants 4.5 s, 6 s, 10 s at
  `0x980021B4..BC`); shutdown `0x9800E6F0` persists the last frame (`VdPersistDisplay`) for the dashboard.
- Resolution hard-coded to 1280×720. No file is read. One XConfig query (user video flags).
- 17 shaders (6 VS, 11 PS, `ps/vs_3_0`, compiler 2.0.9407.0) in `.rdata 0x98000690–0x98002800`:
  container magic `0x102A1101` (VS) / `0x102A1100` (PS), CTAB constant table, then Xenos microcode.
- Boot sound: XEX resource `"audio"` at `0x9807A000` (0x21958 bytes), a RIFF/WAVE in XMA1 (format
  `0x165`), 48 kHz, 67 packets of 2 KiB, about 8 s; fetched by `XexGetModuleSection(handle, "audio")` in
  `0x9800E448`.
- Imports: 104 `xboxkrnl` functions and 10 variables, no `xam`. The PE section table past `.data` is
  stale: trust the XEX security info (image size `0x9C000`).

## 2. Host side

- **Runtime crate** (`crates/runtime`, Rust, plus `ppc.h`): reserves guest memory (§4 of `recomp.md`),
  maps the image at its base, fills each module's indirect table from `function_table.c`, creates guest
  threads, implements `rt_*` (`rt_call_indirect`, `rt_import_missing`, traps, `rt_unimplemented`).
- **Recompiled modules as shared objects**: `recomp --out` → clang (`-O2 -march=x86-64-v2 -fPIC
  -shared`, 2 jobs) → `cache/<image sha1>/<module>.so`, `dlopen`ed by the launcher. Nothing from the dump
  is ever linked into a repository artefact. Import thunks reference weak native symbols
  `xboxkrnl_<ordinal:04x>`: the launcher is linked with `-rdynamic` so `dlopen` binds them to its
  exports.
- **Replacements**: a per-module table (`(guest address, byte signature, native symbol)`) that codegen
  consults: a replaced function's body is not emitted; `f_<addr>` calls the native symbol with the
  `PPCContext`. The signature is the function's words with relocated fields masked (`bl` offsets,
  `lis`/`addi` pairs to image data), so the same D3D build found in another module (dash 17559 is the
  first candidate) is recognised without addresses.
- **Launcher** (`tools/run`): `run <update package or extracted dir> bootanim`: extracts, recompiles if
  the cache misses, loads, plays the XAM role (calls export #1 on a guest thread with `r3` = module
  handle, `r4` = 0), opens a Vulkan window (winit + ash; DRM/KMS comes with the shell), exits when
  `Start` returns.

## 3. Native kernel surface (`crates/kernel`, Rust)

Native exports are `extern "C" fn xboxkrnl_<ordinal>(c: &mut PPCContext)`: arguments in `r3..r10`, result
in `r3`, guest pointers through the runtime's memory helpers.
- **Real**: virtual memory (`NtAllocate/Free/QueryVirtualMemory`), physical memory
  (`MmAllocatePhysicalMemoryEx`, `MmFreePhysicalMemory`, `MmGetPhysicalAddress`, with the 360 physical
  views of `recomp.md` §4), dispatcher objects (events, semaphores, waits single/multiple, timeouts),
  critical sections, spin locks and IRQL (real host mutexes: several guest threads share them),
  threads (`ExCreateThread`, resume, terminate, join through `NtWaitForSingleObjectEx`/`NtClose`), DPCs
  (run on a kernel worker thread), `KeQueryPerformanceFrequency` and the `KeTimeStampBundle` variable,
  `XexGetModuleSection`, `ExGetXConfigSetting` (720p 16:9 defaults), `sprintf` family,
  `XeCryptRandom`, `Rtl*` helpers.
- Guest kernel objects stay in guest memory (the guest initialises their headers); the kernel keeps a
  map from guest address to host object, keyed by the `DISPATCHER_HEADER` type.
- Variables are real guest memory cells: `VdGlobalDevice`, `VdGlobalXamDevice`, `VdGpuClockInMHz` (500),
  `KeTimeStampBundle`, `XboxHardwareInfo`, `XboxKrnlVersion`, `ExThreadObjectType`, the rest zeroed.
- **Stubs that succeed**: `DbgPrint`, `HalSendSMCMessage`, termination notifications, L2 locks, EDRAM
  retraining, clock gating, gamma, scaler, symbolic links, every `Nt*File` (PIX only: fail),
  `XexLoadImage` group (fail).
- `Vd*` stay minimal once D3D is replaced (mode queries return 1280×720); they are needed only by code
  left in guest form.
- Every stub logs its first call. A missing export aborts with its name (Xenia's
  `xboxkrnl_table.inc` gives the names; the table is read at build time from the fetched clone, not
  committed).

## 4. Direct3D replacement (`crates/gpu`)

The animation calls 57 D3D entry points (appendix). D3D on the 360 is close to D3D9; names and arguments are settled by a trace
(step 5.2), not guessed.
- Replace at the **public API boundary** the animation calls: device create/release, render state,
  shaders (`0x98028120` CreateVertexShader, `0x98027F38` CreatePixelShader), textures and buffers
  (create, lock, set), draws (`0x9802BD30`, `0x9802BD78`, `0x9802C190`), resolve (reached through
  `0x9802E190`, body `0x9802D038`), swap `0x980291F0`, persist `0x9802E1E0`.
- **Risk to check first**: D3D accessors inlined into the animation code (writes to the device struct or
  command buffer from `0x9800E000–0x98020EF0`). Each one found is either covered by keeping the device
  struct layout meaningful, or replaced too.
- EDRAM and resolve: render targets are Vulkan images; a resolve is a copy (or a no-op when the target is
  already the texture that is sampled next).
- Shaders: `crates/gpu` gets a Xenos microcode → SPIR-V recompiler run at recompile time; its output is
  cached next to the module. The CTAB names the constants and samplers. Oracle: each of the 17 shaders
  disassembled and checked by hand against its constant names, then the frames.
- Geometry and textures are built at start-up by the animation (`0x98016B48`, procedural textures in
  `0x980200D8..`); their formats are learnt from the trace.

## 5. Audio

Replace the animation's audio functions (`0x9800E448` set-up, `0x9800E550` play, `0x9800E5F0` wait) with
native code: read the `"audio"` resource, decode the XMA1 stream once (libavcodec's `xma1` decoder, dynamic
link, LGPL), play it through PipeWire. The ~338 functions of the audio engine and the XMA MMIO window
(`0x7FEA0000`) are then never reached. A general XAudio/XMA path waits for the dashboard.

## 6. Steps

1. Runtime, loader, `.so` build, kernel surface of §3 with `Vd*` stubs; D3D left in guest form with its
   ring buffer pointed at plain memory. Done when the main loop runs and `Start` returns after ~8 s.
2. Trace: temporary replacements that log arguments and call the guest body, for the 57 entry points,
   over the first frames. Name each entry point here; check for inlined D3D (§4).
3. Shader recompiler for the 17 shaders.
4. Native D3D on Vulkan, window; first frame on screen. Validation: frames compared with a public
   recording of the real boot animation (timings 4.5 s / 10 s as landmarks).
5. Audio (§5); sound in sync with the picture.

Open: what XAM really passes to `Start` (`r3`, `r4`) and whether it uses exports #2 and #3 (to settle
when xam is recompiled; `r4 = 0` until then).

## Appendix: D3D entry points called by the animation

Addresses (`0x98xxxxxx`), roles *inferred* from the PM4 packets and registers they write, to be named by
the trace: `21558` `21620` `21630` (release/destroy) `21960` (CreateDevice) `21D20` `21D80` `21DB8` `21ED8`
`21F68` `221E0` `22240` `22448` `22488` `224B8` `229E8` `235C0` `23768` `240E0` `24200` `24290` `242D8`
`24CD8` `24FB0` `250F0` `268A8` `268B8` `268C0` `268E0` `26A00` `26B38` (resources) `27560` `27638`
`27748` `27950` `27B68` (texture / stream setters) `27C70` `27F38` (CreatePixelShader) `28120`
(CreateVertexShader) `291E8` `291F0` (Swap) `29958` `2ACE8` `2B038` `2B3A8` (scene / fences) `2BD30`
(DrawVertices wrapper, 13 call sites) `2BD78` `2C190` (draws) `2E190` (33 callers; reaches Resolve
`2D038`) `2E1E0` (PersistDisplay) `2E738` `2E800` `2E810` `2E8C0` `2F3B8` (Release, 47 callers)
`2F918` `2F968`. Device internals worth knowing: `338C8` init, `317B8` ring buffer, `330C8` display
mode, `33298`/`33470` interrupt callback, `404F8` shader and constant upload, `29F90` render target
state, ~207 render-state accessors at `22058–27000`.
