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

The animation calls 57 D3D entry points (appendix, named and typed by the step 5.2 trace). D3D on the 360 is close to D3D9
(device-less creators, `BeginTiling`/`EndTiling`, dirty masks). Design of step 5.4, decided 2026-11-28.

### 4.1 What is replaced, what stays guest code

D3D splits into code that only keeps state in guest memory and code that talks to the GPU (command buffer, ring, fences,
EDRAM). Only the second kind is replaced; the first stays recompiled guest code, so the guest objects keep exactly the
layout the animation and the rest of D3D expect, and nothing of it has to be rewritten per XDK build.
- **Stays guest code**: creators of textures, surfaces, buffers, declarations and shaders (they allocate physical memory and
  fill headers and fetch constants), `Lock`/`Unlock`, `GetLevelAddress`, every `Set*` (they write shadows and dirty bits in the
  device struct, like the 130 inlined stores of "Inlined D3D"), `Get*`, `Release`.
- **Native (replaces the guest body)**: the consumers. `Clear`, `DrawVertices`, `DrawIndexedVertices`, `DrawVerticesUP`,
  `Resolve`, `BeginTiling`, `EndTiling`, `Device_SyncPresent`, `Swap`, `PersistDisplay`, `Device_FinishFrame`, and the waits
  `BlockUntilFence` `0x98030058` and `BlockUntilIdle` `0x980316E8` (return at once: native work is complete when a native call
  returns). `Direct3D_CreateDevice` stays guest code (it builds the device struct) but is wrapped: after it returns, the
  native device is created.
- **Wrapped (guest body runs, then a native hook records)**: `CreateVertexShader`/`CreatePixelShader` (shader object →
  container address → `S<n>`), `CreateVertexDeclaration` (object → its elements, copied), the internal render-target setter
  `0x98024948` and `SetDepthStencilSurface` (current colour and depth surfaces, logged: settles the open point of "Frame
  anatomy"), `SetStreamSource`, `SetIndices`, `SetVertexDeclaration`, `SetVertexShader`/`SetPixelShader`, `SetTexture`
  (bindings by object, so the native side needs no struct offset for them).
- **Read from the device struct at each draw**: VS/PS float constants (`dev+0x780`, `dev+0x1780`, 256 big-endian float4 each),
  fetch constants (`dev+0x480 + 24*slot`: textures, with the sampler bits the animation pokes), render-state shadows. Those
  shadows are Xenos register values (formats in Xenia's `register_file`/`xenos.h`, read only): `RB_DEPTHCONTROL` `dev+0x2934`,
  `RB_COLORCONTROL` (alpha test) `dev+0x293C`, `PA_SU_SC_MODE_CNTL` (cull) `dev+0x2948`, `RB_BLENDCONTROL` `dev+0x2FF8`/`+0x2FFC`,
  colour mask (`dev+0x28DC`), and the viewport/scissor shadows (settled, see "Viewport and render-target state" below; all offsets
  in `d3d17559.rs`, decoders in `crates/gpu/src/decode.rs`). The `RB_BLENDCONTROL0` to read is the final value at `dev+0x2938`
  (D3D's raw blend state at `0x2FF8/0x2FFC` is its input; blend disabled stores `0x00010001`).
- **No PM4 is written any more** (all writers replaced). The native layer keeps D3D's fence bookkeeping coherent itself: after
  each native call that would have inserted a fence it stores the next fence number (`*(dev+0x2B1C)`) in the mailbox
  (`*(dev+0x2B10)`), and clears the in-flight count (`dev+0x2B90`). `crates/kernel/src/gpu.rs` (ring follower, idle GPU) is
  deleted; the `Vd*` ring functions become stubs; the vblank callback thread stays (harmless). At `Swap` the native side checks
  that `CP_RB_WPTR` has not moved and reports it once if guest code still submitted something.

All offsets and addresses above belong to D3D build 17559; they live in one table (`crates/gpu/src/d3d17559.rs`), the only
per-build part. Another build (dash, FC3) gets its own table, found by signature later.

### 4.2 Mechanism

- One shim table in `tools/run` defines every `f_<addr>` of the 57 entry points and of the internals above (symbol
  interposition, as `probes.rs`): per entry, `Guest` (forward to the module body), `Wrap(hook)` or `Native(fn)`. The step 5.2
  trace is folded into it (trace before and after whatever runs), so the two never define the same symbol twice.
- `crates/gpu` (Rust, `ash` 0.38, `winit` 0.30, `png`): no knowledge of the module; functions take the `PPCContext` and the
  build table. All Vulkan work runs on the guest thread that calls D3D (one thread here). The window and its event loop live on
  the launcher's main thread; the surface is created from its raw handle and handed over. `--headless` renders without a
  window or swapchain (tests, frame dumps).
- Shaders: `run` writes `cache/<xex sha1>/shaders/` with the step 5.3 tool (same cache rule as the `.so`), and `crates/gpu`
  loads `S<n>.spv` and `S<n>.meta` at device creation. A shader object maps to `S<n>` through its container address.

### 4.3 Rendering model

- **Surfaces and textures** are Vulkan images keyed by guest object address, created on first use from the header (size,
  format from fetch-constant dword 1). The "EDRAM" is the image of the current colour surface (and depth surface).
- **Draw**: vertex data read from guest memory (VB address from its header, or the `DrawVerticesUP` pointer) for the range the
  draw uses, byte-swapped by element type (32-bit words for float and `D3DCOLOR` elements, 16-bit for 16-bit indices), copied
  into a per-frame host-visible ring buffer. Vertex input: one binding per stream (stride from `SetStreamSource`), one attribute
  per `vfetch` location of the `.meta`, its format from the declaration element with the same usage/usage index. Primitive
  types: list, strip, fan as in Vulkan; quad list and rect list rewritten to an indexed triangle list.
- **Pipelines** cached by (VS, PS, vertex layout, topology, blend, depth, cull, colour mask, target formats, samples).
  Dynamic viewport and scissor. Viewport: from the shadow registers, positive height (the translated vertex shaders already
  negate Y, so D3D's +1 stays at the top; a negative height on top turned every pass upside down), D3D depth range kept,
  shifted by +0.5 px (half-pixel verdict in step 4, batch 5).
- **Constants**: the two 4 KiB blocks byte-swapped into a per-draw slice of a uniform ring (bindings of `shaders.md` §5).
  **Textures**: resolve outputs are already images; CPU-filled textures (linear, from `GetLevelAddress`) are uploaded from guest
  memory on first bind and again when a hash of their bytes changes; samplers from fetch-constant dwords 0 and 3 (filters,
  address modes), cached.
- **Clear**: colour/depth/stencil by flags, on the current surfaces (or rects). **Resolve**: copy of the source rectangle (NULL:
  the destination's extent) of the current colour surface into the destination texture's image, MSAA resolved, optional clear
  afterwards by flags. **Tiling**: tiles are a hardware limit, not a semantic. Between `BeginTiling` and `EndTiling` the native
  side renders once into a 1280x720 colour+depth pair (cleared as `BeginTiling` asks), and `EndTiling` resolves it into the
  destination texture.
- **Swap**: blit the front-buffer texture to the swapchain image, present with FIFO (the vertical blank paces the animation;
  today it runs at 950 fps). `PersistDisplay`: keep the last image (nothing reads it before the dashboard).
- MSAA: surfaces keep their header's sample count (4x, see batch 5); `Resolve`/`EndTiling` use `vkCmdResolveImage`.
- Validation layers on in debug builds (`WN_VK_VALIDATION=1` forces them).

### 4.4 Validation

- `--dump-frames <dir> --dump-at <ms,...>` (or frame numbers) writes the front buffer as PNG at those swaps; headless works.
- Oracle: a public recording of the real boot animation (fetched with `yt-dlp` into `cache/`, never committed), frames
  extracted with `ffmpeg` at the same times from the first frame (4.5 s and 10 s landmarks), compared by eye side by side.
  Done when the sequence matches in shapes, colours and timing; differences are listed in §6.

### 4.5 Batches (Sonnet agents, Opus review after each)

1. Shim table (trace folded in), `crates/gpu` skeleton: instance, device, window or headless, `Swap` presenting the
   front-buffer image cleared to a colour, fence bookkeeping, waits replaced, `gpu.rs` deleted, frame dump. `Start` still
   returns, the animation paced at 60 Hz.
2. Wrappers and resources: shaders loaded, declarations, bindings, surfaces and textures as images, uploads; logs of the RT
   setter and the viewport shadows at the first draws.
3. Draws and state: pipelines, vertex and constant upload, `Clear`. First geometry on screen.
4. `Resolve`, tiling, `Swap` of the real front buffer, `PersistDisplay`. Whole animation; comparison with the video.
5. MSAA 2x, half-pixel and remaining differences.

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
2. Trace. **Done (2026-11-28).** `run <xex> bootanim --trace-d3d [--trace-frame N]...` (`tools/run/src/d3d.rs`, same symbol
   interposition as the probes; off by default). Each of the 57 entry points logs call number, address, name, `lr`, `r3..r10`,
   `f1..f4` and a 56-byte dump of every pointer-looking argument; the return line gives `r3` (and a dump of the returned
   object for creators). Only calls whose `lr` lies in the animation (`0x9800E000-0x98020EF0`) are traced and counted, the
   D3D-internal calls are counted apart. Frame = span between two `Swap` calls. The first 3 frames plus the frames named by
   `--trace-frame` go to `cache/trace-d3d.log` (gitignored, about 0.7 MB for 4 frames); the per-entry totals print at exit.
   Result: appendix, "Frame anatomy", "Inlined D3D".
3. Shader recompiler for the 17 shaders. **Done (2026-11-28)**, see `shaders.md`: `crates/xenos`,
   `recomp-cli <xex> --shaders <dir>` writes disassembly, GLSL, SPIR-V and `.meta` per shader; all 17 pass `spirv-val`.
4. Native D3D on Vulkan, window; first frame on screen. Validation: frames compared with a public
   recording of the real boot animation (timings 4.5 s / 10 s as landmarks).
   **Batch 1 done (2026-11-28).** `tools/run/src/d3d.rs` is the shim table (`Guest` / `Wrap` / `Native` per `f_<addr>`, the
   `--trace-d3d` trace folded in); `crates/gpu` holds the Vulkan instance/device (discrete GPU first, validation in debug
   builds or `WN_VK_VALIDATION=1`), the winit window (main thread) or `--headless`, and `Swap`, which presents a 1280x720
   image cleared to a colour that follows the frame number, paced at 60 Hz. Natives: Swap, SyncPresent, FinishFrame,
   PersistDisplay, the two waits; Clear, draws, Resolve, tiling are no-ops. `crates/kernel/src/gpu.rs` is gone (the vblank
   thread moved to `video.rs`); the 17559 offsets are in `crates/gpu/src/d3d17559.rs`. `Start` returns after ~11 s (release).
   Run: `cargo run --release -p run -- '$flash_bootanim.xex' bootanim [--headless] [--dump-frames <dir> --dump-at 0,100]`
   (frame numbers count `Swap` calls from 0; PNGs are `frame-<n>.png`).
   **Batches 3-4 done (2026-11-28).** `crates/gpu/src/draw.rs`: one command buffer per frame (begun at the first call after
   a `Swap`, submitted and fenced by `present`), dynamic rendering (Vulkan 1.3) into the images of the current surfaces,
   layouts tracked per image (full barrier at each change), a 24 MiB host-visible ring for vertices, indices, the two 4 KiB
   constant blocks and texture uploads (a bigger ring fails with out-of-device-memory on the 6 GB discrete GPU). Draws build
   pipelines from a state key (shaders, vertex layout, topology, blend, depth, cull, colour mask), take attributes from the
   declaration element of the same usage, byte-swap vertices (32-bit words) and indices (16-bit), turn quad lists into
   indexed triangles, restart strips on `0xFFFF`, and use a negative-height viewport (the shadows' `YSCALE = -h/2` is the
   D3D convention). CPU textures are uploaded with their endian swap and fetch swizzle, re-uploaded when a hash of their
   bytes changes; resolve outputs stay images. `Clear` uses 360 flags (`0xF` colour, `0x10` depth, `0x20` stencil; the colour
   is `D3DCOLOR`), `Resolve` and `EndTiling` are image copies, `BeginTiling` switches to a 1280x720 pair (cleared, viewport
   and scissor = union of the tile rectangles). `Swap` presents the texture it is given. Facts found on the way:
   `DrawIndexedVertices` is `(dev, prim, baseVertex = r5, startIndex = r6, indexCount = r7)` (the ribbons draw slices of one
   index buffer); the index buffer header holds the size in whole dwords (an odd count of 16-bit indices is one short);
   texture fetch constants carry the guest address of the data (`0xE0xxxxxx` view), not a physical page; `PA_SU_SC_MODE_CNTL`
   bit 2 set means counter-clockwise front faces (the other way round, every closed mesh was culled inside out).
   Debug: `WN_DUMP_OBJS=0x1032f2c0,...` with `--dump-at` also writes those images; `WN_GPU_LOG` also counts draws per shader pair.
   **Result.** The whole sequence renders and `WN_VK_VALIDATION=1` reports no error or warning over a full run (about 635
   frames in 10.6 s). Against the video (frames at 60 Hz, `ffmpeg -ss N/60`; the timeline follows wall time, so our frame N
   matches the video within about 0.1 s): background gradient, white sphere with its lighting, green/yellow ribbons (the five
   glow layers and the large layer included), the blur halo, the green X appearing on the sphere, the fade into the logo and
   the "XBOX 360" text all match in shape, colour and timing (side by side images in the session notes: 1.0 s, 3.4 s, 4.5 s,
   8.0 s). **Differences (floor shadows and MSAA fixed in batch 5, which also found the frames were upside down):** the floor shadows (soft ellipses under the ribbons and the sphere) are missing or misplaced: the
   floor quad `S5/S6` asks for a normal its declaration does not have (we feed an up vector) and its shadow map comes out
   too small; the video's ribbons have a painterly softness from compression; MSAA is off (1x), so edges are harder than the
   hardware's 2x; the half-pixel offset is not applied; `PersistDisplay` keeps the last image but nothing re-presents it.
   **Batch 5 done (2026-11-28).** *Deterministic mode*: `--fixed-dt` (or `WN_FIXED_DT=1`) forces Update's `dt` (f1, read from the
   guest clock by the main loop at `0x9800FE20`, capped) to 1/60 s in the probe; 629 Update calls, `dt` sum 10.483 s, frame N =
   N/60 s. Two runs are pixel-identical except the sphere's textures (random noise, not clock driven). Video offset: our frame N
   is video frame N+7 (checked at 60, 210, 270: best match of 1080p frames, `ffmpeg -vf select=eq(n,N+7)`); the video has 506
   frames (8.4 s) and a 1-3 px crop, so it ends before our 629 frames (static logo). *Shadows*: not the normal (S5's `cndeq`
   makes `o1.x` 1.0 for the real fallback vector too) but a global Y flip. `naga` negates `gl_Position.y` in every translated
   VS, and the viewport had a negative height as well: all passes ran upside down. Passes that only sample their own
   screen-space quads flipped back, and the final fade pass hid it from frame ~200 on; the shadow map, sampled with light-space
   coordinates (`v = (1 - clip_y) / 2`), landed 128 - row away from the floor. Fix: positive viewport height (cull winding
   inverted accordingly). Frames 60 and 210 were upside down before. The missing normal is patched by D3D as a normalised
   8_8_8_8 fetch at offset 0 of stream 0 with its stride (`0x9803F8B0`, unmatched path), now implemented (the floor's normal is
   the low bytes of its X coordinate); no effect on the picture. *MSAA*: 4x. `CreateRenderTarget`'s MultiSample is 2 and in
   the 360 enum 2 = `D3DMULTISAMPLE_4_SAMPLES` (Xenia `xenos.h`: 1x 0, 2x 1, 4x 2); header code 2; three 240-row tiles of 1280
   x 4 samples x (colour + depth) fill the 10 MiB of EDRAM, 2x would need two. Surfaces and the tile pair are 4x images, the
   pipelines 4x, `Resolve`/`EndTiling` are `vkCmdResolveImage`; `WN_NO_MSAA=1` goes back to 1x. *Half pixel*: the animation's
   quads carry `-0.5 px` (x) and `+0.5 px` (y, clip space) corrections at every size (blur, fade), i.e. `PIX_CENTER` is D3D
   zero and the hardware adds 0.5 px (Xenia does the same): the viewport is shifted by +0.5 px (`WN_NO_HALF_PIXEL=1` to
   disable). The video's compression and crop hide a half pixel, so this rests on the quad data and Xenia, not on a pixel
   diff. *Other*: `RB_COLORCONTROL` is `0x8700000C` on most draws (alpha test on, func 4 greater, reference not found in the
   device struct, probably 0) and `0x87000007` on others; not implemented, since discarding alpha 0 changes nothing under
   the source-alpha blends and the frames match. `BeginTiling` now reads its arguments: flag bit 0 = skip the clear (1 after
   the first frame, the background quad overwrites colour and depth), clear colour from the `D3DVECTOR4` pointer (black),
   z; partial colour-channel `Clear` flags (never used here: 0x3F and 0x30 only) clear all channels with a one-time warning.
   Frames 60, 210, 270, 480 against the video: shapes, colours, ribbons, sphere, X, text and the soft floor shadows match.
   **Remaining differences:** the video's compression softness and crop; slightly stronger specular on the sphere than the
   video at 3.5 s; the sphere textures' noise; the 1280x720 large-layer images fail with out-of-device-memory when another
   program fills the 6 GB GPU (seen once, nothing to do with this code); `PersistDisplay` still re-presents nothing.
5. Audio (§5); sound in sync with the picture.
   **Done (2026-11-28).** `crates/audio` (decode and playback) and `tools/run/src/sound.rs` (the shims for `0x9800E448`
   Setup, `0x9800E550` Play, `0x9800E5F0` Wait, whose semantics are in that file's header). Setup decodes the `"audio"`
   resource once (8.108 s, 48 kHz stereo, about 30 ms), Play starts it through PulseAudio/PipeWire (`pa_simple`, loaded with
   dlopen), Wait blocks until it has ended; the animation calls Setup then Play before its first `Update` (frame 0) and again
   at the end of the timeline when it loops. The XAudio engine is never reached: no `XAudioRegisterRenderDriverClient`,
   no render-driver thread, no `XAudioSubmitRenderDriverFrame`. Decoding is FFmpeg's `xma1` through a small C shim
   (`crates/audio/src/xma.c`, built by `cc`; links `libavformat`/`libavcodec`/`libavutil`). Options: `--mute` / `WN_MUTE=1`
   (silent, still takes the sound's duration; `--headless` plays unless muted; no sound server is a soft failure),
   `WN_AUDIO_WAV=<path>` (decoded PCM), `WN_AUDIO_RAW=<path>` (the RIFF resource). Validation: our WAV equals
   `ffmpeg -i res.wav -f wav` sample for sample (778 378 samples, 0 differing); the video's audio starts 6.2 frames after
   ours (envelope cross-correlation, 103 ms; `silencedetect` at -50 dB: 0.295 s against 0.198 s, 5.8 frames) where play is
   at our frame 0 = video frame 7: within one frame. A windowed run plays the 8.1 s stream to the end without error.

Open: what XAM really passes to `Start` (`r3`, `r4`) and whether it uses exports #2 and #3 (to settle
when xam is recompiled; `r4 = 0` until then).

## Frame anatomy

Shaders are indexed S0..S16 by container address (list at the end of this section). The device is `*0x98077954` (guest `0x103E0700`).

**Created at start-up**: the device (1280x720 X8R8G8B8, 2x MSAA, D24FS8, one back buffer); `CreateRenderTarget` x4: RT 1280x256
2xMSAA `0x103E6FD0`, RT 1280x720 `0x103E7010`, DS 1280x256 2xMSAA `0x103E7050`, DS 1280x720 `0x103E7090` (a 240-row tile with MSAA
fits the 10 MiB EDRAM); two 1280x720 front-buffer textures `0x103E70D0`/`0x103E7120` (tiled 8888, alternate every frame);
render-to-texture targets (tiled 8888): 320x180 x5 (`0x1032F2C0 F310 F360 F3B0 F450`), 1280x720 (`0x1032F400`), 128x128
(`0x1032F230`); CPU-filled linear 8888 textures (`Texture_GetLevelAddress`, mip tail from level 3): 256x256 x3, 256x128 x2; 39
vertex buffers, 11 index buffers, 13 vertex declarations, the 17 shaders. Texture header: `+0` common, `+4` refcount, `+28..+48` the
6-dword Xenos fetch constant (dword 0 bit 31 tiled; dword 1 bits 0-5 format, 12-31 base address >> 12; dword 2 width-1 (13 bits),
height-1 (13 bits)). Vertex buffer header: `+24` address, `+28` size. Mesh vertices: float3 position, float3 normal, float2 uv
(stride 32), 16-bit tri-strip indices (a few tri-lists). `DrawVerticesUP` data: float3+float2 (stride 20) or float3 (stride 12).

**Frame 1** (12 draws, between `Swap` 0 and 1): (1) `Clear`, strip 0x421E indices S2/S3, `Resolve` to 128x128, blur quad S0/S11
+ `Resolve`, quad S0/S12 + `Resolve` (strips of 4 vertices, texture = the resolved one); (2) the same again (second layer);
(3) `BeginTiling` (3 tiles), quad list of 4 vertices S13/S14, `DrawVertices` strip of 4 S5/S6, then blend on (src alpha /
inv src alpha), mesh 0x421E S9/S10 sampling the 256x256 texture, mesh 0x70D x3 S15/S16; `EndTiling` into front buffer
`0x103E7120`; `SyncPresent`; `Swap`. RT: the device default (RT0 `0x103E6FD0`, DS `0x103E7050`).

**Steady frame** (about 650 calls mid-run; 2 glow layers at frame 600, 5 at 2000, 4-5 later), in order:
1. Per-frame dynamic data: 3x `VertexBuffer_Lock`, CPU fill (0x5550 bytes), `Unlock`; `GetRenderTarget`/`GetDepthStencilSurface`.
2. **Glow layers**, 2 to 6: `Clear(0x3F)` (a colour per layer), the layer's meshes (`DrawIndexedVertices`, S2/S3, 2 to 10 draws),
   `Resolve` (source rect NULL: the extent comes from the destination) into a 320x180 texture, then a separable blur
   ping-pong on that texture: quad S0/S11 + `Resolve`, quad S0/S12 + `Resolve`, twice (4 quads, 4 resolves). 128x128 in the first
   frames.
3. Optional **large layer**: `SetDepthStencilSurface(0x103E7090)`, `Clear`, meshes, quads, `Resolve` to the 1280x720 texture
   `0x1032F400`, 4 blur passes (quad + `Resolve`) at 1280x720; then DS restored to `0x103E7050`.
4. **Final scene** pre-pass: `Clear`, meshes S2/S3, `Resolve` to 128x128, two blur passes.
5. `BeginTiling(flags 1, 3 tiles 1280x240)`: background quad list S13/S14, strip S5/S6, `AlphaBlendEnable(1) SrcBlend(6)
   DestBlend(7)`, composite meshes (S2/S3, S9/S10 and S15/S16 with the procedural textures), a 19-vertex triangle fan S0/S1;
   `EndTiling(front buffer)` resolves the tiles.
6. Late frames only, **fade overlay** after `EndTiling`: DS 1280x720, `Clear(0x30)`, quad list S0/S8 sampling the front buffer, a
   mesh, 2 fans (DestBlend 1 then 7), `Resolve` back into the front buffer.
7. `Device_SyncPresent`, `Swap(front buffer)`.

Mid-run totals per frame: 33 `DrawIndexedVertices`, 33 `DrawVerticesUP`, 1 `DrawVertices`, 30 `Resolve`, 8 `Clear`, 63 shader
pairs, 98 vertex and 50 pixel constant uploads, 40 `SetTexture`. Every sampled texture but the 5 procedural ones is a `Resolve` output.
**Viewport and render-target state** (settled by batch 2, `WN_GPU_LOG=1` logs frames 1 and 3, `WN_GPU_LOG=1,3,300` any list):
- The RT switch is done by the *internal* setter `0x98024948` (called from D3D's own code, not from the animation's call sites):
  it stores the surface at `dev+0x3210+4*i` and, for RT 0, calls `0x980248B8`, which copies the surface words to the shadows
  (`+24` -> `RB_SURFACE_INFO` `dev+0x2880`, `+28` -> `RB_COLOR_INFO` `dev+0x2884`) and then applies the default viewport
  (global at `0x98002AA0`: x 0, y 0, w 65535, h 65535, z 0..1) through `SetViewport`'s body `0x980245B0`, which **clamps it to the
  target's size** (header `+36`; while tiling, to the extents at `dev+0x34F4/0x34F8`). `SetDepthStencilSurface` stores at
  `dev+0x3220`, `+28` -> `RB_DEPTH_INFO` `dev+0x2888`. That is how the passes get their extent with no viewport call: each pass has a
  render-target *surface* of exactly its size (128x128 `0x1032F280`, 320x180 `0x1032F4A0`, 1280x720 `0x103E7010`, tile buffer 1280x256
  `0x103E6FD0`), viewport and scissor equal that size, and the `Resolve` with a NULL source rect takes the destination's size.
- Shadows (all 32-bit host-order words of the guest struct): `PA_CL_VPORT_XSCALE..ZOFFSET` floats at `dev+0x2908..0x291C`
  (XSCALE = w/2, XOFFSET = x + w/2, YSCALE = -h/2, YOFFSET = y + h/2, ZSCALE = maxz - minz, ZOFFSET = minz; `SetViewport`'s own
  arguments as stored: `dev+0x32E0` x, y, w, h, minz, maxz); `PA_SC_WINDOW_SCISSOR_TL/BR` `dev+0x28C4/0x28C8` (left | top << 16,
  right | bottom << 16; the scissor rect `SetScissorRect` `0x98023FE8` stores at `dev+0x32FC` is only its input; it intersects the
  viewport rectangle when `dev+0x3000` is set); `PA_CL_VTE_CNTL` `dev+0x294C` (`0x43F`: scale and offset of x, y, z enabled);
  `RB_DEPTHCONTROL` `+0x2934`, `RB_COLORCONTROL` `+0x293C`, `PA_SU_SC_MODE_CNTL` `+0x2948`, `RB_COLOR_MASK` `+0x28DC`.
  `PA_SC_WINDOW_OFFSET` is **not** shadowed: `0x98021A38` writes it to the ring (0 outside tiling, minus the tile origin per tile).
- Current surfaces (from the wrapped setters, matching the device struct at every consumer call). Frames 1 and 3: DS is
  `0x103E7050` (1280x256, header says 4 samples) throughout. Passes of the glow layers: RT 0 = `0x1032F280` (128x128, 4x): `Clear`,
  mesh `DrawIndexedVertices` S2/S3, `Resolve` into texture `0x1032F1E0` (first layer) or `0x1032F230`, then blur quads S0/S11 and
  S0/S12 with their `Resolve`s into the same texture. Final scene: `SetRenderTarget(0, 0x103E6FD0)` (1280x256, 4x) just before
  `BeginTiling`; draws S13/S14, S5/S6, S9/S10, S15/S16 into it; `EndTiling` resolves into the front buffer. Later frames add
  `0x1032F4A0` (320x180) for glow layers and `0x103E7010` + DS `0x103E7090` (1280x720, 1x) for the large layer, then restore.
- Native `BeginTiling` must do what the guest body did at `0x9802B1D0`: set the viewport to the union of the tile rectangles
  (1280x720; `SetRenderTarget` had clamped it to 1280x256) and `EndTiling` (`0x9802B388`) restores the default viewport.
- Vertex declaration elements are 12 bytes: dword 0 = stream << 16 | byte offset, dword 1 = Xenos vertex format word (low 6 bits
  `VertexFormat`: 57 float3, 37 float2, 38 float4, 6 8_8_8_8; the rest are swizzle/sign bits, constant here), dword 2 = method
  (byte 0), usage (byte 1, D3DDECLUSAGE: 0 position, 3 normal, 5 texcoord, 10 colour), usage index (byte 2), byte 3 is stack garbage.
  End marker: stream 0xFF. The 13 declarations: float3 + float3 + float2 (stride 32), float3, float3 + float2, float3 + float4.
- Surface header (`CreateRenderTarget`): `+24` `RB_SURFACE_INFO` (pitch bits 0-13, samples code bits 16-17: 0 1x, 1 2x, 2 4x; the
  surfaces called "2x MSAA" above carry code 2: 4 samples, settled in batch 5), `+28` `RB_COLOR_INFO`/`RB_DEPTH_INFO` (EDRAM base), `+32` depth only, `+36` size (width-1 in bits
  18-31, height-1 in bits 3-17), `+40` D3D format. A vertex buffer header's `+24/+28` are the two dwords of a vertex fetch constant
  (address `& ~3`, a physical view `0xE0xxxxxx`; size in dwords bits 2-25 of `+28`).

Shaders (container address): S0 `0x98000690` VS (quad), S1 `0x980007D8` PS, S2 `0x980008E0` VS (mesh), S3 `0x98000A08` PS (mesh),
S4 `0x98000AD0` PS, S5 `0x98000D60` VS, S6 `0x98001018` PS, S7 `0x98001128` PS, S8 `0x98001248` PS (fade), S9 `0x98001528` VS,
S10 `0x98001740` PS, S11 `0x98001C40` PS (blur), S12 `0x98001EF0` PS (blur), S13 `0x98002338` VS, S14 `0x98002418` PS, S15
`0x98002658` VS, S16 `0x980027A0` PS. Roles come from the use, not from the microcode.

## Inlined D3D

Scan of `0x9800E000-0x98020EF0` for stores whose base register comes from the device global `0x98077954`, for PM4 literals
(`lis 0xC0xx`) and for the `stwu rX, 4(cursor)` idiom: **no command-buffer write, no register access**. 130 direct stores into the
device struct, all "write a shadow value, then `ld/or/std` a dirty bit"; the draw functions (`0x9802C190`, `0x9802BD78`,
`0x9802BD30`) flush the shadows, as `0x98027560` does for its own writes.
- **Pixel-shader constants** (`dev+0x1780+16*reg`, dirty mask `dev+8`): c0 (a float4 colour/fade factor per draw) at `0x9800EE50`,
  `0x98010460`, `0x98010EC4`, `0x9801120C`, `0x98011EDC`, `0x980196A8`, `0x9801A0BC`, `0x9801A2C0`, `0x9801C26C`, `0x9801DEC8`,
  `0x9801E244`, `0x9801E29C`, `0x9801F1EC`; c1, c2 at `0x9801A0FC`, `0x9801A12C`, `0x9801A2EC`; c33 (`+0x1990`) at `0x9801C9A8`, `0x9801C9F8`.
- **Vertex-shader constant** c12 (`dev+0x840`, dirty mask `dev+0`): `0x980120E8`.
- **Sampler bits of the fetch constants** (`dev+1152+24*stage`, dwords 0 and 3, dirty mask `dev+24`): stage 0 at `0x980100D8`,
  `0x98010104`, `0x98010124`, `0x98012148`, `0x9801A328`, `0x9801DDC0`, `0x9801E144`; the loop over stages 0..6 at
  `0x9800EF18-0x9800EF7C` (address-mode bits, indexed stores).
Verdict: not a blocker, but the replacement must keep a guest device struct with these fields at their offsets (VS constants
`+0x780`, PS constants `+0x1780`, fetch constants `+0x480`, dirty masks `+0/+8/+24`) and read them at each draw. Nothing to patch in the animation.

## Appendix: the 57 D3D entry points

Confidence H(igh) 29, M(edium) 23, L(ow) 5. `dev` is `*0x98077954`. Calls per frame: frame 1 / frame 3200 (mid-run), `0`
= never executed by the animation in the traced run (init-only or unused paths). Signatures are PowerPC `r3..r10`/`f1`
order; a `dirtyMask` is the 64-bit mask the caller precomputes (bit for the register group).

| Address | Name | Signature | Calls | Conf |
|---|---|---|---|---|
| `0x98021558` | D3DDevice_Release | (dev) | 1 shutdown | H |
| `0x980215E0` | D3DDevice_AcquireThreadOwnership | (dev) | 1 | M |
| `0x98021620` | D3DDevice_ReleaseThreadOwnership | (dev) | 0 | L |
| `0x98021630` | D3DDevice_UnbindAll | (dev): RT/DS, streams, shaders, samplers to NULL | 1 shutdown | L |
| `0x98021960` | Direct3D_CreateDevice | (adapter, devType, hwnd, behavior, pPresentParams, ppDevice) | 1 init | H |
| `0x98021D20` | SetRenderState_CullMode | (dev, mode): low 3 bits of the mode-control register `dev+0x2948` | 0 | M |
| `0x98021D80` | SetRenderState_AlphaTestEnable | (dev, bool): bit 3 of `dev+0x293C` | 0 | M |
| `0x98021DB8` | SetRenderState_AlphaBlendEnable | (dev, bool): bit 31 of `dev+0x2FFC` | 1 / 1 | M |
| `0x98021ED8` | SetRenderState_SrcBlend | (dev, blend): bits 0-4 of `dev+0x2FF8` | 1 / 1 | M |
| `0x98021F68` | SetRenderState_DestBlend | (dev, blend): bits 8-12 of `dev+0x2FF8` | 1 / 3 | M |
| `0x980221E0` | SetRenderState_AlphaRef | (dev, uint8): stored as float at `dev+0x2904` | 0 | M |
| `0x98022240` | SetRenderState_AlphaFunc | (dev, cmp): bits 0-2 of `dev+0x293C` | 0 | M |
| `0x98022448` | SetRenderState_ZEnable | (dev, bool): bit 1 of `dev+0x2934` | 0 | M |
| `0x98022488` | SetRenderState_ZWriteEnable | (dev, bool): bit 2 of `dev+0x2934` | 0 | M |
| `0x980224B8` | SetRenderState_ZFunc | (dev, cmp): bits 4-6 of `dev+0x2934` | 0 | M |
| `0x980229E8` | SetRenderState_ColorWriteEnable | (dev, mask4) | 0 | M |
| `0x980235C0` | SetSamplerState_MinFilter | (dev, sampler, filter): fetch constant dword 3 | 5 / 32 | M |
| `0x98023768` | SetSamplerState_MagFilter | (dev, sampler, filter): fetch constant dword 3 | 5 / 32 | M |
| `0x980240E0` | SetStreamSource | (dev, stream, vb, offset, stride, dirtyMask) | 8 / 40 | H |
| `0x98024200` | SetIndices | (dev, ib) | 6 / 33 | H |
| `0x98024290` | GetRenderTarget | (dev, index) -> surface (AddRef) | 1 / 3 | H |
| `0x980242D8` | GetDepthStencilSurface | (dev) -> surface (AddRef) | 0 / 2 | H |
| `0x98024CD8` | SetDepthStencilSurface | (dev, surface) | 0 / 4 | H |
| `0x98024FB0` | SetRenderTarget | (dev, index, surface): tail call of the internal setter | 0 | M |
| `0x980250F0` | Texture_Unlock | (texture, level): cache flush of the written data | 0 (init) | M |
| `0x980268A8` | BaseTexture_GetLevelCount | (texture) -> n | 5 / 0 | M |
| `0x980268B8` | BaseTexture_GetTailBaseLevel | (texture) -> level where the mip tail starts | 5 / 0 | L |
| `0x980268C0` | Texture_GetLevelAddress | (texture, level, pLocked, pRect, flags) -> address | 48 / 0 | M |
| `0x980268E0` | CreateTexture | (w, h, depth, levels, usage, format, pool, type=3) | 13 / 0 | H |
| `0x98026A00` | CreateRenderTarget | (w, h, format, multisample, quality, lockable, ppSurface) | 2 / 0 (+4 at init) | H |
| `0x98026B38` | SetTexture | (dev, sampler, texture, pendingMask) | 9 / 40 | H |
| `0x98027560` | SetVertexShaderConstantF | (dev, start, pData, vec4Count, dirtyMask64) | 16 / 98 | H |
| `0x98027638` | SetPixelShaderConstantF | (dev, start, pData, vec4Count, dirtyMask64) | 10 / 50 | H |
| `0x98027748` | SetPixelShader | (dev, ps) | 12 / 63 | H |
| `0x98027950` | SetVertexShader | (dev, vs) | 12 / 63 | H |
| `0x98027B68` | SetVertexDeclaration | (dev, decl) | 11 / 62 | H |
| `0x98027C70` | CreateVertexDeclaration | (pElements, 12-byte entries) -> decl | 13 / 0 | H |
| `0x98027F38` | CreatePixelShader | (pContainer) -> ps | 11 / 0 | H |
| `0x98028120` | CreateVertexShader | (pContainer) -> vs | 6 / 0 | H |
| `0x980291E8` | Device_SyncPresent | (dev): wait/fence PM4 packet before Swap | 1 / 1 | L |
| `0x980291F0` | Swap | (dev, frontBufferTexture, pParams) | 1 / 1 | H |
| `0x98029958` | Device_FinishFrame | (dev): resolve to black + state reset, shutdown path | 0 | L |
| `0x9802ACE8` | Clear | (dev, count, rects, flags, color, z(f1), stencil) | 2 / 8 | H |
| `0x9802B038` | BeginTiling | (dev, flags, tileCount, tileRects, clearColor, z(f1), stencil) | 1 / 1 | H |
| `0x9802B3A8` | EndTiling | (dev, flags, resolveRects, destTexture, clearColor, z(f1), stencil, params) | 1 / 1 | H |
| `0x9802BD30` | DrawVerticesUP | (dev, prim, vertexCount, pData, stride) | 5 / 33 | H |
| `0x9802BD78` | DrawVertices | (dev, prim, startVertex, vertexCount) | 1 / 1 | M |
| `0x9802C190` | DrawIndexedVertices | (dev, prim, startIndex?, baseVertex?, indexCount, primCount) | 6 / 33 | M |
| `0x9802E190` | Resolve | (dev, flags, srcRect, destTexture, destPoint, level, face, clearColor, z(f1), stencil, params) | 6 / 30 | H |
| `0x9802E1E0` | PersistDisplay | (dev, frontBufferTexture, pParams) | 1 shutdown | H |
| `0x9802E738` | CreateVertexBuffer | (length, usage, ...) -> vb | 39 / 0 | H |
| `0x9802E800` | VertexBuffer_Unlock | (vb) | 14 / 3 | M |
| `0x9802E810` | CreateIndexBuffer | (length, usage, format) -> ib | 11 / 0 | H |
| `0x9802E8C0` | IndexBuffer_Unlock | (ib) | 11 / 0 | M |
| `0x9802F3B8` | Resource_Release | (resource) -> refcount | 1 / 5 | H |
| `0x9802F918` | VertexBuffer_Lock | (vb, offset, size, flags) -> void* | 14 / 3 | H |
| `0x9802F968` | IndexBuffer_Lock | (ib, offset, size, flags) -> void* | 11 / 0 | M |

Device internals worth knowing: `338C8` init, `317B8` ring buffer, `330C8` display mode, `33298`/`33470` interrupt callback, `404F8`
shader and constant upload, `29F90` render target state, `28D30` fence/wait packet writer, `24948` internal SetRenderTarget, `2D038`
Resolve body, ~207 render-state accessors at `22058-27000` (only the 14 above are called by the animation).
