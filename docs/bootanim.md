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
   **Done (2026-11-28).** Run: `cargo run -p run -- 'dumps/extracted/17559/$flash_bootanim.xex' bootanim`
   (a direct XEX path; update packages come later). The first run recompiles and builds
   `cache/<xex sha1>/bootanim.so` (about 15 s with two clang jobs; `--rebuild` forces it, a change of
   `ppc.h` invalidates it). Result: `Start` returns `r3 = 0` after 10.6 s of wall time, about 10 600 `Update` and
   `Render` calls, the sum of the `dt` passed to `Update` is 10.50 s (the animation runs unthrottled,
   about 950 frames per second: nothing paces `Swap` to the vertical blank yet, only the timeline is
   in real time). 71 exports are called (about 500 000 calls, mostly `KeGetCurrentProcessType`, spin locks,
   IRQL raises and critical sections), no `rt_import_missing`, no `rt_unimplemented`.
   Debug aids: `WN_KTRACE=1` logs every kernel call with its arguments, `WN_GPUDEBUG=1` the PM4 packets,
   `WN_TIMEOUT=<s>` (default 120) prints every guest thread's recompiled call chain when `Start` does
   not return, `WN_READY_AFTER_MS` (default 500) delays the XAM "ready" call below.
   - **Code.** `crates/runtime` (memory with the 360 physical views, range allocators, indirect tables,
     guest threads, `rt_*`, fault handler that reports the guest address), `crates/kernel` (the 104
     imports and 10 variables, one `xboxkrnl_<ordinal>` per import through the `exports!` / `stubs!`
     macros, call counters and `WN_KTRACE`; ordinal names for messages are generated at build time from the
     fetched Xenia table, never committed), `tools/run` (module build, loader, XAM role, probes on the main
     loop). The launcher is linked with `-rdynamic`; the module is built with default symbol
     interposition, so `tools/run/src/probes.rs` can count `Update`/`Render` by defining the same
     `f_<addr>` symbols (default interposition also costs a PLT call per guest call: to be revisited
     with `-fno-semantic-interposition` once the probes go away). `xex` gained the resource table
     (header `0x2FF`) for `XexGetModuleSection`.
   - **XAM role.** `Start(r3 = module handle block, r4 = 0)` on a guest thread. Export #2 takes one
     argument: `#2(0)` sets `0x98077761` ("the dashboard is ready, you may end"), `#2(non-zero)` sets
     `0x98077760` (stop now). `Update` returns false (after `0x9800E6F0` shutdown, `VdPersistDisplay`)
     only when the timeline has passed its end mark (10 s) **and** `0x98077761` or `0x98077760` is set,
     so the launcher plays XAM and calls `#2(0)` 500 ms after `Start`; without it the animation loops
     (replaying the sound) for ever. The `Start` return value is 0. Export #3 is not used yet.
   - **Findings, in the order they bit.** (a) The audio engine indexes per-CPU tables with
     `PCR + 0x10C` (current CPU, 0..5): `KeSetAffinityThread` must change it (`0x20` = CPU 5) and
     `ExCreateThread` takes it from `flags >> 24`, else the render-driver thread dereferences null.
     (b) The 4 KiB physical view at `0xE0000000` starts at physical `0x1000`:
     `MmGetPhysicalAddress(0xE0012000)` is `0x13000`, which is also what D3D computes inline for GPU
     addresses (`(addr >> 20 + 512) & 0x1000`), so the memfd is mapped at that offset for that view.
     (c) D3D reads `KTHREAD + 0x58` (of the thread behind `r13 + 0x100`) as a millisecond clock for its
     5 s GPU-hang timeout; it is refreshed every millisecond for every guest thread.
     (d) D3D needs the vertical blank: `VdSetGraphicsInterruptCallback`'s callback must be called as
     `cb(0, context)` at 60 Hz with `D1MODE_VBLANK_STATUS` (`0x7FC86544`) bit 0 set; its handler performs
     the queued swaps. A kernel thread does that.
     (e) **What D3D waited on.** The GPU register window `0x7FC80000` and the XMA window `0x7FEA0000` are
     plain memory (D3D writes `CP_RB_WPTR` at `+0x714`, the swap scanout address at `+0x6110`, and reads
     the vblank status at `+0x6544`; nothing faulted). D3D (`Swap`, `0x980291F0`) then spins in
     `BlockUntilFence` (`0x98030058` / spin loop `0x98021200`) for a fence the GPU "never wrote". The
     primary ring is only a list of indirect-buffer packets (`0xC0013F00 addr size`) pointing into a 2 MiB
     command buffer; fences are `EVENT_WRITE_SHD` writes to a mailbox at `*(dev + 0x2B10)` (word 0: fence,
     word 1: command buffer position). `crates/kernel/src/gpu.rs` is therefore a small command
     processor: a thread follows the ring from the read pointer to `CP_RB_WPTR`, executes only
     `EVENT_WRITE_SHD` / `MEM_WRITE` (also inside indirect buffers), skips every other packet, and writes
     the read pointer back through `VdEnableRingBufferRPtrWriteBack`'s address. No draw is interpreted
     (about 2.8 million packets skipped over the run). That is not enough: D3D also waits for fences that
     are in segments it never submits (the flush at the end of `Swap` finds nothing to kick, then waits
     for the next fence number) and, at shutdown, `BlockUntilIdle` (`0x980316E8`) spins until
     `*(dev + 0x2B90)` (an in-flight submission count that is only ever incremented) is zero. Both are
     satisfied by playing an idle GPU: every millisecond the follower stores the device's next fence
     number (`*(dev + 0x2B1C)`) in the mailbox and clears the counter (`dev` = `VdGlobalDevice`). D3D's
     own recovery (a 5 s timeout, then a "GPU is hung" report and software fences) does the same, but too late; the
     offsets belong to D3D build 17559 and disappear with the D3D replacement (step 4).
     (f) The audio engine needs its render-driver client callback (`XAudioRegisterRenderDriverClient`)
     called every 256 samples at 48 kHz (5.33 ms) from a kernel thread; the callback hands the engine
     frames to produce and blocks until `XAudioSubmitRenderDriverFrame`. The XMA context is a small
     physical block. No sound is produced yet (step 5).
     (g) `ExTerminateThread` cannot unwind the recompiled call chain: the thread parks for good.
   - **Open.** `XexGetProcedureAddress(0, 0x369)` is called once (the module handle is 0: probably a
     kernel-module lookup); it fails and the animation does not care. The wall time is 10.6 s, not 8 s:
     the 8 s of the plan is the sound, the timeline is 10 s. Frame pacing to the vertical blank is for step 4.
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
