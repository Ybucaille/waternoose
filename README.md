# waternoose

**Xbox 360 on Linux, natively: static recompilation, no emulation.**

> **Legal.** waternoose ships no game files, no console system files and nothing
> extracted from them. You dump your own console and your own games.

## Vision

A fullscreen Linux "console": drop a dump, it is recompiled once into native
x86-64 code and added to the library. At run time nothing is emulated.

- **CPU**: games, `xboxkrnl` and the dashboard are statically recompiled from
  PowerPC/VMX128 to x86-64. No interpreter, no JIT.
- **GPU**: no Xenos emulation. The XDK's Direct3D code, linked into every game,
  is recognised by signature and replaced with direct Vulkan rendering.
- **System**: the kernel layer talks straight to Linux (mmap, io_uring, evdev,
  PipeWire).
- **Display**: boots straight into DRM/KMS, no X or Wayland.
- **Memory**: the console address space is mapped as is, close to its 512 MB.
- **Dashboard**: the real dashboard, recompiled from your own NAND dump: its
  menus, settings, sounds and animations. Settings once written to flash live
  in a file on disk.
- **Catalogue**: the dead Marketplace tab points to a curated catalogue of free
  homebrew games and apps, installed in one click. No commercial games, ever.
- **Sync**: your own library of dumps syncs peer to peer between your own
  devices, and never leaves them.

## Layout

| Path | Role |
|---|---|
| `crates/xex` | ISO, GOD and XEX loading and decryption |
| `crates/ppc` | PowerPC and VMX128 decoder |
| `crates/recomp` | Static recompiler: PowerPC to C, compiled by clang (design in `docs/recomp.md`) |
| `crates/runtime` | Guest memory, context and calls shared by recompiled code |
| `crates/sigs` | Signature matching for XDK and engine functions |
| `crates/kernel` | Native `xboxkrnl` and `xam` layer on Linux |
| `crates/gpu` | Direct3D to Vulkan |
| `crates/audio` | XMA decoding |
| `crates/input` | Controllers |
| `crates/shell` | Fullscreen KMS frontend |
| `crates/catalogue` | Homebrew catalogue behind the Marketplace tab |
| `tests/hw` | Test programs run on real hardware for ground truth |
| `tools` | Dev tools |
| `docs` | Notes and design |

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
