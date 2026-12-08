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
- **Direct3D.** XDK newer than 17559, yet `sigs` against the boot animation matches 57 of 62 entries (level 0) and both
  device slots (`VdGlobalDevice` `0x82000914`, `VdGlobalXamDevice` `0x82000918`). Not matched: `SetPixelShaderConstantF`,
  `CreatePixelShader`, `CreateVertexShader`, `DrawVerticesUP` (missing) and `SetRenderTarget` (5 692 candidates).
- **Shaders.** Dunia keeps its compiled shaders in `shadersobj*.dat` (*inferred* from the names), not in the XEX, so the
  offline pass of `tools/run/src/shaders.rs` (which scans the image) finds few or none. Translating GPU microcode when the
  game creates a shader, with a disk cache, is allowed: the rule against JIT is about CPU code.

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

## 3. Validation

Oracle: a capture of the Xbox 360 version's start (publisher logos, Bink intro, title screen, main menu) to fetch into
`cache/oracle/` (never in git), compared as the dashboard was (layout, colours, timing). Until then, the logs and frame
dumps (`--dump-frames`).

## 4. Steps

Each step ends with a run (`CLAUDE.md`).
1. **Build and launch.** `default.so`, role `game`, `\Device\CdRom0` on the host directory, xam launching the disc title.
   Done when FC3's entry runs its CRT and `main`, and the first blocker is named (missing export, fault, wait).
2. **Kernel, xam and files to the first frame.** Imports the game reaches, `.fat`/`.dat` reads, threads, TLS, content
   and profile calls answered "offline, no profile signed in" where the game allows it.
3. **Direct3D.** The four missing entries and `SetRenderTarget`, shaders created at run time, first frames (logos, Bink).
4. **Menus, input, sound.** Title screen and main menu navigable with the controller, XAudio/XMA as in dash.
5. **In game.** Load a level; then frame rate and correctness against the oracle.
