# Second milestone: the dashboard

Goal: the 17559 dashboard (`dash.xex`, PE `dash.exe`) recompiled and running natively on top of the recompiled system
library (`xam.xex`, PE `xamc.dll`) and the native kernel (`crates/kernel`), its home screen drawn through Vulkan and
navigable with a controller. Same rules as the boot animation (`bootanim.md`): static recompilation only, the GPU side of
Direct3D native, the kernel native, nothing of the dump in the repository.

Facts below come from a read of the two images (2026-11-29; verified unless marked *inferred*).

## 1. The modules

| | `xam.xex` (`xamc.dll`) | `dash.xex` (`dash.exe`) |
|---|---|---|
| Base, image size | `0x815F0000`, `0x610000` | `0x92000000`, `0x1028000` |
| Entry | `0x81696AF0`, `DllMain(handle, reason, reserved)` | `0x92196610`, CRT start of a title |
| Functions (`--report`) | 19 232 | 37 999 (2.0 M instructions, 0 `rt_unimplemented`) |
| Imports | `xboxkrnl` 443 functions + 20 variables | `xam` 522 functions, `xboxkrnl` 284 functions + 16 variables |
| Exports | 1604 (ordinals `0x1..0xB4A`; 194 `Xui*`, 56 `D3D*`) | none used |
| Direct3D | XDK build 17559 at about `0x81836338–0x818A0E78` | XDK build 17559 at `0x921A3FE8–0x921CA090` |

- **Imports of dash.** The import header counts names, not libraries: dash has three libraries (two `xam.xex` blocks, one
  `xboxkrnl.exe` block); the parser read only two until commit `c867ae7`. Every `xam` ordinal dash imports is exported by xam
  except `0x3DB` (`g_XuiAutomation` in Xenia's table, imported through a thunk: to settle when it is first reached).
  Families: NetDll 84, XamUser 47, XamShow 45, XamContent 30, XamGet 49, XamLoader 16, XamProfile 16, XamNui 15, XamTask 13,
  no `Xui*` (dash links its own XUI runtime). Kernel side, by call sites: critical sections (~3150), `ExGetXConfigSetting`
  (184), `KfLowerIrql`, `Nt*File`, `XexLoadImage`/`XexGetProcedureAddress`/`XexGetModuleSection`, XAudio/XMA, `VdSwap`.
- **Imports of xam**, by family: Xe 104 (XeCrypt/XeKeys ~82, Xex 22), Ke 49, Nt 37, Vd 34, Rtl 28, Ex 22, XInput 21,
  XAudio 19, Hal 16, Ob 12, Io 12, Mm 11, Nic 10, Etx 9, Drv 8, XVo 8, Mtp 8, Usb 7, about 70 others. 102 of the 463 are
  already in `crates/kernel` (the boot animation's). Variables: the boot animation's plus `XboxKrnlBaseVersion`,
  `IoFileObjectType`, `IoDeviceObjectType`, `ExEventObjectType`, `ExMutantObjectType`, `ExConsoleGameRegion`,
  `XexExecutableModuleHandle`, `UsbdDriverLoadRequiredEvent`, `UsbdBootEnumerationDoneEvent`, `StfsDeviceErrorEvent`,
  `KeDebugMonitorData`, `KeCertMonitorData`, `VdHSIOCalibrationLock`.
- **xam start.** `DllMain` runs the CRT init `0x817399A8`, registers the module (`0x816E0B58`), and for reason 1 calls
  `0x816968A8`: title-terminate notifications, `Drv*Callback`s, a timer, then about 20 subsystem inits (`0x81699DF0`,
  `0x816BA650`, `0x816C9EA0`, …); a failure ends in `KeBugCheckEx` (`0x81696A98`). Ten `ExCreateThread` sites (which run at
  init: *inferred*, subsystem inits).
- **Title launch.** `XamLoaderLaunchTitle` (#`0x1A4`, `0x816A1820`) → `XamLoaderLaunchTitleEx` (#`0x1A5`, `0x816A0D70`:
  symbolic links, then `XexUnloadTitleModules`) → `0x8169E680` (`XexLoadExecutable`, `XexLoadImageFromMemory`) →
  `XexStartExecutable` (`0x816A096C`). The dashboard path is `\SystemRoot\dash.xex`, then `\Device\Flash\dash.xex`, then
  `\Device\Harddisk0\SystemExtPartition\%08X\dash.xex`. xam names no boot animation: the kernel starts it (*inferred*).
  About 60 auxiliary `*.xex` (hud, signin, xlivebase…) are loaded with `XexLoadImage` (14 call sites); the update ships 25.
- **dash start.** CRT (`XGetAVPack`, `KeTlsAlloc`), command line split into `argv` (`0x921986E8`), `main` at `0x921870A0`:
  `XamSetDashContext`, `XdfInitialize`, `XamGetLocale`/`XamGetLanguage`, subsystem inits, `XamLoaderGetLaunchData`
  (`0x921817E0`); main loop not located yet (*inferred*: `0x9218A850` or a XUI thread). Three `ExCreateThread` sites
  (`0x92197A74`, `0x92392E88`, `0x92815568`); other work runs on `XamTask*` pools. 3670 `rt_privileged` (`mfmsr`/`mtmsrd`
  around CRT spin locks) and 1853 `rt_trap`.
- **Resources of dash.** 36 XEX resources, about 5.9 MB: 35 `XUIZ` packages (XUI scenes, skins, Lua: `consoles`,
  `dashcomm`, `controlp`, `contapp`, `neon`, `network`, `SharedUI`, `hubapp`, `dashuisk`, `dashmain`…) and the `FFFE07D1`
  XDBF (title metadata). URIs seen: `common://` (174), `sharedres://`, `file://`, `controlpack://`, `section://`,
  `preview://`, `memory://`, `langpack://L.%s.%S.xzp`. Fonts are update files (`SegoeXbox-Light.xtt`, `xenonclatin.xttp`).

## 2. Running the two modules

- **Build.** `run` recompiles every module it may load from the update package into the cache, as for the boot
  animation: `xam.so`, `dash.so`, then the auxiliaries when they are first needed (`XexLoadImage` of a module not in the
  cache fails with a message naming it; nothing is translated at run time). dash and xam are 2.0 M and ~1 M instructions:
  build with at most 2 clang jobs and check `free -g` (14 GB cap); split the C into more files if one `.c` needs too much.
- **Loading.** `xam.so` is loaded first (`RTLD_GLOBAL`), then `dash.so`; a module's import `<lib>_<ordinal>` resolves to the
  native kernel, else to the other module's `export_<lib>_<ordinal>` (`recomp.md` §11, unchanged). Indirect calls already
  search every loaded module's table. Guest memory gets each image at its base; the kernel keeps a module list (handle =
  guest `LDR_DATA_TABLE_ENTRY`, *inferred* layout from Xenia's `xex2_info`/`X_LDR_DATA_TABLE_ENTRY`) that
  `XexGetModuleHandle`, `XexGetProcedureAddress`, `XexGetModuleSection` and `XexExecutableModuleHandle` read.
- **Start, as the console does.** The launcher calls xam's `DllMain(handle, 1, 0)` on a guest thread, then
  `XamLoaderLaunchTitle("\SystemRoot\dash.xex", 0)`. The kernel's `XexLoadExecutable` maps the cached `dash.so` image and
  `XexStartExecutable` starts the title thread at the entry point. The launcher no longer plays XAM: xam does.
- **Files.** `Nt*File` and `Io*` are real, over a device tree: `\SystemRoot` and `\Device\Flash` = the files of the
  update package, read-only, read straight from the PIRS container (`crates/xex` STFS); `\Device\CdRom0`, `\Device\Mu*`,
  `\Device\Mass*`, `\Device\Harddisk0` absent at first (`STATUS_NO_SUCH_DEVICE`: a console without a hard drive boots
  its dashboard). A host directory for `\Device\Harddisk0` comes when profiles or caches need it. Symbolic links
  (`ObCreate/Delete/TranslateSymbolicLink`) are a real table.
- **Kernel growth.** The union of xam's and dash's kernel imports (about 500) is written by family; every stub logs its first
  call, a missing export aborts with its name. Real: Ke/Ex/Ob/Rtl/Mm/Nt as for the boot animation, plus mutants, timers,
  APCs and `KeTlsAlloc`; XeCrypt (SHA-1, HMAC, RC4, DES, AES, RSA, BigNum: RustCrypto crates or plain Rust) because xam
  checks hashes and signatures of what it reads. Stubs reporting "nothing connected": USB, `Nic*`/`Etx*` (cable unplugged,
  so the network stack in xam stays offline), `XVo*`, `Mtp*`, `Hid*`, `Drv*` callbacks registered and never called.
  `XeKeys*`: no keyvault (keys fail, *to check* that xam tolerates it; the user's NAND stays optional).
- **Privileged instructions.** `mfmsr`/`mtmsrd` read and write a per-thread MSR copy (EE bit only); the spin locks they
  guard are already real host locks.

## 3. Direct3D

dash, xam and the boot animation link the same D3D build: 286 of the boot animation's 287 D3D functions are found in dash
identical once `bl` offsets, `lis`/`addi`/`ori` immediates and load/store displacements of globals are masked; 328 of its
646 functions in xam with branch offsets masked. The device structure offsets of `crates/gpu/src/d3d17559.rs` are therefore
shared; what changes per module is the function addresses and `DEVICE_GLOBAL`.
- **`crates/sigs`.** Signatures computed from the boot animation's bodies (the reference build), matched in each module at
  build time, give the per-module address table (`Swap`, `Clear`, draws, `Resolve`, tiling, waits, creators, setters). A
  mismatch or an ambiguous match stops the build with the name. Known dash addresses: `Swap` `0x921A5AD8`, `SyncPresent`
  `0x921A5AD0`, `FinishFrame` `0x921A6240`, `Clear` `0x921AD110`, `DrawIndexedVertices` `0x921B9790`, `DrawVertices`
  `0x921B9378`, `DrawVerticesUP` `0x921B8D50`, `Resolve` `0x921AF870`, `PersistDisplay` `0x921B1CA8`, `CreateDevice`
  `0x921A4A50`, `BlockUntilFence` `0x921AFF68`, `BlockUntilIdle` `0x921B1780`; xam: `Swap` `0x81841890`, `BlockUntilFence`
  `0x81843658`, `BlockUntilIdle` `0x81844BA0`. The five `Unlock`/`GetLevelAddress`-like small functions need their end
  found from `.pdata` or the next function, not the first `blr`.
- **Shim table per module.** The 57-entry table of `tools/run` becomes data keyed by (module, entry name); the `f_<addr>`
  interposed symbols are generated per module from the signature table, so two modules never clash (their addresses
  differ). `DEVICE_GLOBAL`: `CreateDevice` only writes its out-parameter; D3D reads the device as `**slot`, where `slot` is the
  module's import slot of `VdGlobalDevice` (0x1be; `VdGlobalXamDevice` 0x1bf for xam's device), read from its imports.
- **Two devices.** dash renders with its own device (`VdGlobalDevice`); xam keeps a second one (`VdGlobalXamDevice`) for the
  Guide and notifications drawn over the title (*inferred*). The native side holds one Vulkan context and one state per
  guest device; each `Swap` presents the title's front buffer and composites xam's last one on top when xam has presented.
  The first milestone needs only dash's device; xam's is wired the same way and checked when it first draws.
- **New entry points.** dash calls far more of D3D than 57 entry points (XUI: textures of many formats, DXT, render states).
  `--trace-d3d` on dash lists them; each consumer that reaches the GPU gets a native body, the rest stays guest code (same
  split as `bootanim.md` §4.1). Shaders: dash's and xam's containers are found and translated by the step 5.3 tool (they are
  created from memory at run time too: XUI's are in the module, *to check*).

## 4. Input and sound

- **Input.** `XInput*`/`XInputd*` native in the kernel (xam's 21 imports), fed by a host gamepad (evdev through `gilrs`) and
  the keyboard of the window as a fallback; one controller, port 0.
- **Sound.** The dashboard plays through XAudio and XMA (`XMACreateContext` ×2, render-driver client). First: the client is
  registered and its callback driven at the audio period with silence; then a general XMA decoder (the libavcodec shim of
  step 5.5 generalised to contexts and loops) and mixing to PipeWire.

## 5. Validation

- Oracle: a public recording of the 17559 dashboard booting to its home screen (YouTube, fetched with `yt-dlp` into
  `cache/oracle/`, never committed), offline, no profile: compared by eye at the same instants, plus `--dump-frames`.
- Done when the home screen matches in layout, text, colours and animation, and the controller moves between pivots and
  opens a settings page. Not part of the milestone: Xbox Live, profiles, media, discs, the Guide.

## 6. Steps

Each step ends with a run and a comparison (`CLAUDE.md`): the trace and logs for the first ones, the oracle from step 6.4.
1. **Multi-module loader.** Build `xam.so` and `dash.so` (memory within the cap), load both, module list and `Xex*`
   module functions, `DllMain(…, 1, 0)` of xam on a guest thread, kernel stubs by family. Done when `DllMain` returns 1
   (or the first blocker is named), no `rt_import_missing`.
2. **Title launch and files.** Device tree over the PIRS package, symbolic links, `XexLoadExecutable`/`XexStartExecutable`,
   `XamLoaderLaunchTitle` reaching dash's `main`; XeCrypt. Done when `main` runs its inits and the threads it starts wait
   on something identifiable (logged).
3. **`crates/sigs` and D3D in dash.** Signature table, per-module shims and `DEVICE_GLOBAL`, `--trace-d3d` of dash, first
   native frames (clear colours, then XUI quads). Done when the first XUI scene is on screen.
4. **XUI to the home screen.** New consumers and formats (DXT, A8, 4444…), fonts, alpha test and partial colour clears
   (left open by step 5.4), comparison with the oracle.
5. **Input.** Controller, navigation between pivots, a settings page.
6. **Sound and boot chain.** XAudio/XMA path; the boot animation started first by the kernel role, dash taking over the
   persisted display.
