# waternoose

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![Rust](https://img.shields.io/badge/rust-2021-orange?logo=rust)](Cargo.toml)
[![Platform: Linux](https://img.shields.io/badge/platform-Linux-informational?logo=linux&logoColor=white)](#requirements)
[![Vulkan](https://img.shields.io/badge/graphics-Vulkan-a41e22?logo=vulkan&logoColor=white)](docs/bootanim.md)
[![Status: experimental](https://img.shields.io/badge/status-experimental-yellow)](#status)

**Xbox 360 on Linux, natively: everything runs as native code.**

> **Legal.** waternoose ships no game files, no console system files and nothing
> extracted from them. You dump your own console and your own games. See
> [Getting your own files](#getting-your-own-files).

Xbox 360 system software and games are recompiled once, ahead of time, from
PowerPC/VMX128 to native x86-64. Code that this pass misses is meant to be converted when
the title first reaches it, then kept (planned: today such code stops the title). The kernel (`xboxkrnl`) is rewritten natively in Rust, the XDK's Direct3D code is
recognised by signature and replaced with Vulkan, and Xenos GPU shaders are translated to
SPIR-V at build time.

![Build-time pipeline and run-time layout](docs/img/pipeline.svg)

## Why / how it works

- **CPU.** `xex` decrypts and decompresses an executable, `ppc` decodes it, `recomp`
  emits C, and clang builds it into a native shared object. There is no interpreter.
  Converting missed code on demand is planned. Design: [docs/recomp.md](docs/recomp.md).
- **GPU.** No Xenos emulation and no command-stream processing. Direct3D is linked into
  every title as XDK code; `sigs` finds its entry points by signature and `gpu` replaces
  the GPU side with a native Vulkan device. Xenos shader microcode is translated to SPIR-V
  at build time by `xenos` ([docs/shaders.md](docs/shaders.md)).
- **Kernel.** `xboxkrnl` is reimplemented export by export in Rust on top of Linux
  primitives. The system library (`xam`) and the dashboard are not rewritten: they are
  recompiled from the official update package and run on that kernel.
- **Audio and input.** Mixed frames go to PulseAudio/PipeWire; XMA is decoded with
  libavcodec. Controllers come from gilrs, or from the keyboard.

## Status

Experimental. The project is a stack of milestones, each validated against a reference.

| Milestone | State |
|---|---|
| Decoder and recompiler: integer, FPU, VMX/VMX128, jump tables | Done. Xenia's PPC instruction tests as oracle: 1480 pass, 0 fail |
| Native kernel, Direct3D on Vulkan, Xenos shaders to SPIR-V | Done for the boot animation |
| Boot animation, image and sound | Done, checked against a recording of a real console |
| Dashboard 17559: `xam` and `dash` load, native D3D, first screens, input, audio path | Working |
| Dashboard text and home screen (XUI) | In progress |
| First commercial title | Next |

Known gaps: some Direct3D features (alpha test, partial channel clears), XMA audio is not
yet proven on real data, and the dashboard stops at its first-run screens. Details in
[docs/bootanim.md](docs/bootanim.md) and [docs/dashboard.md](docs/dashboard.md).

## Requirements

- Linux x86-64 with a Vulkan driver (a window is opened through winit; no X or Wayland
  requirement is enforced by the code).
- Rust toolchain (stable, edition 2021).
- `clang`: recompiled modules are built with it (`-march=x86-64-v2`).
- FFmpeg libraries (`libavformat`, `libavcodec`, `libavutil`), linked dynamically.
- PulseAudio or PipeWire with the PulseAudio compatibility layer (`libpulse-simple`,
  loaded at run time; without it playback is silent).
- Memory: recompiled `xam` and `dash` are large; the first build takes several GB of RAM
  and some minutes, then is cached.

## Getting your own files

The repository contains no copyrighted file. You supply:

- the system update package (a signed PIRS container) from your own console or update
  media, which holds `bootanim`, `xam`, `dash` and the other system modules;
- your own games, if you go further.

`dumpcheck` checks a file, including the signature and hash chain of a PIRS package, and
extracts its members:

```sh
cargo run -q -p dumpcheck -- <package> [--extract '<name>' <outdir>]
```

Files live under `dumps/`, which is git-ignored. Provenance and checksums of the public
files used during development are in [docs/dumps.md](docs/dumps.md).

## Build and run

```sh
cargo build --release
cargo run --release -p run -- 'dumps/extracted/17559/$flash_bootanim.xex' bootanim
WN_GRACE_MS=5000 cargo run --release -q -p run -- 'dumps/extracted/17559/$flash_dash.xex' dash
```

The first run recompiles and builds the module with clang, then caches it. Useful options
of `run`: `--headless`, `--mute`, `--fixed-dt`, `--rebuild`, `--trace-d3d`,
`--dump-frames <dir> --dump-at <n,...>`.

Environment variables: `WN_PAD_SCRIPT=20:A,...` (scripted presses: seconds since launch,
works headless), `WN_MUTE`, `WN_TIMEOUT`, `WN_AUDIO_WAV`, `WN_VK_VALIDATION=1`,
`WN_GPU_LOG=1`.

Keyboard mapping (when no gamepad is present):

| Key | Button | Key | Button |
|---|---|---|---|
| Arrows | D-pad | Enter / Esc | A / B |
| X / Tab | X / Y | Space / Backspace | Start / Back |
| Q / E | Shoulders | F1 | Guide |
| W A S D | Left stick | Z / C | Triggers |

## Workspace layout

| Path | Role |
|---|---|
| `crates/xex` | STFS/PIRS and XEX2 loading: hash chain, signature, AES, LZX |
| `crates/ppc` | PowerPC, FPU, VMX and VMX128 decoder |
| `crates/recomp` | Static recompiler, PowerPC to C |
| `crates/runtime` | Guest memory, context and helpers shared by recompiled code |
| `crates/sigs` | Signature matching of XDK Direct3D entry points |
| `crates/kernel` | Native `xboxkrnl` and `xam` support layer |
| `crates/xenos` | Xenos shader parser, disassembler, GLSL and SPIR-V output |
| `crates/gpu` | Direct3D replaced by a native Vulkan device |
| `crates/audio` | Audio output and XMA decoding |
| `tools/run` | Builds and runs a recompiled module (boot animation, dashboard) |
| `tools/recomp` | Recompiler command line (`--report`, `--out`) |
| `tools/dumpcheck` | Inspects and verifies PIRS, XEX and bootloader files |
| `tools/xenia-tests` | Fetches Xenia's PPC tests for the oracle |
| `tests/hw` | Test programs for ground truth on real hardware |
| `docs/` | Design notes |

`crates/input`, `crates/shell` and `crates/catalogue` are placeholders for later work.

## Testing

```sh
cargo test -q
tools/xenia-tests/fetch.sh
cargo test -q -p recomp --test xenia -- --ignored --nocapture
```

The second block fetches Xenia's PPC instruction tests (not committed) and runs the
recompiled code against them; set `XENIA_FILTER=<text>` to select tests. Tests that need
your own dumps are `--ignored`.

## Goals

Longer term: a fullscreen console-like front end (DRM/KMS), a curated catalogue of free
homebrew, and a library of your own dumps synced between your own devices. None of it
is started yet.

## Legal note

waternoose ships no game files, no console system files and nothing extracted from them.
You dump your own console and your own games. No commercial game is distributed or
sourced by this project.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
Third-party notices: [THIRD_PARTY.md](THIRD_PARTY.md).

## Acknowledgements

Studied as references, not copied: [Xenia](https://github.com/xenia-project/xenia)
(instruction tests, GPU and kernel behaviour), [XenonRecomp](https://github.com/hedge-dev/XenonRecomp)
(recompilation approach), [free60](https://free60.org) (file formats) and
[xbox-reversing](https://github.com/emoose/xbox-reversing) (STFS tools). Sister project:
nativ64.
