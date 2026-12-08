# Third milestone: Far Cry 3

Goal: the user's Far Cry 3 disc (EUR, `dumps/fc3/Far.Cry.3.EUR.X360-ZTM/`, never in the repository) recompiled and
running natively on top of the recompiled xam and the native kernel, as the dashboard does (`dashboard.md`): static
recompilation only, Direct3D native through signatures, the kernel native.

Facts below come from `dumpcheck`, `recomp-cli --report` and `sigs` on `default.xex` (2026-12-08; verified unless marked
*inferred*).

## 1. The module

| | `default.xex` (`default.exe`) |
|---|---|
| Title, media | `0x5553088C`, media `0x6F6EAD36`, version 0.0.0.2, disc 1/1 |
| Base, image size | `0x82000000`, `0x2060000` (AES-128-CBC + LZX, decrypts with the retail key, `MZ` ok) |
| Entry | `0x82342D50` (CRT start of a title) |
| Functions (`--report`) | 159 638 (124 143 from `.pdata`), 6 868 275 instructions, 0 `rt_unimplemented` |
| Imports | `xam.xex` 280, `xboxkrnl.exe` 384 (built against 2.0.21173, minimum 2.0.15574: our 17559 xam is above) |
| TLS | 64 slots, raw data `0x83FE6400` (0x14 bytes) |
| setjmp / longjmp | `0x83615650` / `0x83615920` (native since e9a6ecf) |
| Sections of note | `BINK*` and `RAD*` (Bink video and RAD audio, plain CPU code), `.XBMOVIE`, `.XBLD` (XDK library list) |

- **Indirect branches.** 52 165 `bctrl`/`blrl`, 2 090 unresolved `bctr` (vtables, function pointers): all go through the
  runtime's function table, as in dash. 60 index a table without a bound check: a fault there names its address.
- **Disc files.** Dunia 2 archives: `*.fat` (index) + `*.dat` (data) pairs (`common`, `startup`, `ige`, `shadersobj`,
  `sound`, `sound_<language>`, `worlds/…` 4.3 GB), `UplayBrowser.xex` + `.dat`, `UplayMedia`, `AvatarAssetPack`, `nxeart`.
  The game reads them through `Nt*File` on its `game:` device (*inferred*: the usual XDK layout).
- **Direct3D.** XDK newer than 17559, yet `sigs` against the boot animation matches 59 of 62 entries and both device
  slots (`VdGlobalDevice` `0x82000914`, `VdGlobalXamDevice` `0x82000918`). `SetRenderTarget` (`0x83662730`) is a lone
  `b SetRenderTarget_internal`, told apart by its callee; `SetPixelShaderConstantF` (`0x8365DF38`) by cutting the
  reference body at its first `blr`. Truly absent: `CreatePixelShader`, `CreateVertexShader` and `DrawVerticesUP` are
  inlined in the game (its callers build the object and call the helpers `0x8365E980`/`0x8365E9C0`; `DrawVerticesUP`
  is `BeginVertices` plus a copy at the call site). The D3D shims are on in the game role.
- **Shader objects (21173).** `Set{Pixel,Vertex}Shader` receive an object with type word at +0 (`7` pixel, `6` vertex)
  and no container to find in the game's data: the microcode is copied to GPU memory, pointer at +0x18 (pixel) or +0x20
  (vertex). A pixel object keeps its container's header, state and info blocks (no constant table) from +0x28, which
  give the literal and code sizes; a vertex object keeps nothing (code length from its control flow, info block empty).
  The state block holds PM4 words the runtime patches at bind time (do not hash it). `crates/gpu` reads the object when
  it is bound and translates at run time (cache `<shader dir>/rt/`).
- **Shaders.** Dunia builds its shaders from its data files, not the XEX (the offline pass finds none). Run-time
  translation works for most pixel shaders; open: vertex shaders without position export (literals or info needed,
  *to check*), scalar `setp_*` opcodes and depth export are `unsupported` in `crates/xenos`.
## 2. Running it

- **Build.** `default.so` is 3.4 times dash: split the C into enough files, at most 2 clang jobs, `free -g` first (14 GB
  cap). Built once into the cache like the others.
- **Role `game`.** `run <disc dir>/default.xex game`: as `dash`, xam's `DllMain` on a guest thread, the title module
  loaded by the launcher; no boot animation by default. `\Device\CdRom0` becomes the disc directory on the host, read-only
  (today it is absent, `crates/kernel/src/fs.rs`), and xam launches `\Device\Cdrom0\default.xex` through
  `XamLoaderLaunchTitle` (#`0x1A4`), which creates the title's `game:`/`d:` links (`dashboard.md` §1, "Title launch").
- **xam launches dash by itself** today (`tools/run/src/dash.rs`, "already started the dashboard"). In game mode it must
  launch the disc instead: find what decides it (launch data, tray state, `XamLoaderGetDvdTrayState`, a disc present on
  `CdRom0`…) and give it a disc in the tray, as the console does at boot with a game inserted. A launcher-side override is
  a fallback, named in the log.
- **Kernel and xam growth.** FC3's imports not yet provided are listed at load (a missing export aborts with its name);
  stubs log their first call, as before.

## 3. Fibers

Found at step 2 (2026-12-08). Dunia runs its jobs on its own fibers: `f_8237E408` makes one context per worker,
`f_8362B0E0` converts the thread (context stored at kthread+0x164), `f_8362B1C0` creates a fiber (stack from
`MmCreateKernelStack`), `f_8362B300`/`f_8363CE50` switch: save the non-volatile registers into the current context,
load the target's, then tail-call `KeSetCurrentStackPointers` (xboxkrnl #`0x9B`). Xenia's version sets r1, the stack
bounds of the kthread and the PCR, then resumes the guest at `lr`. A recompiled function cannot "resume at lr": the
current fiber's host frames are live on the host stack.

Design: **one host coroutine per guest fiber, keyed by its guest stack**, generic in the kernel (no game addresses).
- `KeSetCurrentStackPointers(sp, …, stack base, limit)` sets the guest bounds as Xenia does, then: the calling
  coroutine is suspended under the guest stack it was running on; if a coroutine is suspended under the target stack,
  it is resumed (it returns from its own `KeSetCurrentStackPointers` call, which is exactly where its guest code left
  off); otherwise a new coroutine starts the guest at `lr` with the registers the switcher loaded. The first stack of a
  host thread is its own (no coroutine to create).
- Registers: the switcher has loaded the target's registers into the running `PPCContext` before the call; the resumed
  side must see them (copy the context into the resumed coroutine's if each has its own, keep the thread's r13).
  First check whether the generated C keeps registers in the context across calls or in C locals.
- Threads: check first whether a fiber is ever resumed on another host thread than the one that suspended it (log the
  thread per switch). If never, one host coroutine library (e.g. `corosensei`) per thread is enough; if it happens,
  thread-locals (runtime context pointer, kernel thread state) must be handed over at each switch.
- Facts (checked at step 2): the generated C keeps every guest register in the `PPCContext` across calls (no C
  locals), so all coroutines of a thread share one context and no copy is needed. Arguments of the switch:
  r3 = new sp (ctx[48]), r4 = kthread, r5/r6 = stack base, r7 = stack limit. At the 6 first switches (one per worker
  thread) each fiber starts on its own host thread's stack and switches straight back to the thread's own stack:
  no migration seen. r3 = ctx[48] is non-zero at the first switch (e.g. `0x40a6ffb0`, stored by `f_8362B1C0` as
  stack top - 0x50); the zero seen earlier was the converted thread's own context, which is only filled at its
  first save.
- Fibers ending (`ExitThread` in a fiber, deletion) and their stacks (`MmDeleteKernelStack`) free the coroutine.

## 4. Validation

Oracle: a capture of the Xbox 360 version's start (publisher logos, Bink intro, title screen, main menu) to fetch into
`cache/oracle/` (never in git), compared as the dashboard was (layout, colours, timing). Until then, the logs and frame
dumps (`--dump-frames`).

## 5. Steps

Each step ends with a run (`CLAUDE.md`).
1. **Build and launch.** `default.so`, role `game`, `\Device\CdRom0` on the host directory, xam launching the disc title.
   Done when FC3's entry runs its CRT and `main`, and the first blocker is named (missing export, fault, wait).
2. **Kernel, xam and files to the first frame.** Imports the game reaches, `.fat`/`.dat` reads, threads, TLS, content
   and profile calls answered "offline, no profile signed in" where the game allows it.
3. **Direct3D.** The four missing entries and `SetRenderTarget`, shaders created at run time, first frames (logos, Bink).
4. **Menus, input, sound.** Title screen and main menu navigable with the controller, XAudio/XMA as in dash.
5. **In game.** Load a level; then frame rate and correctness against the oracle.
