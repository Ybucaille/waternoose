# Dumps

Console files waternoose works from. None of them is in the repository: they live under
`dumps/` (git-ignored). This page records only metadata: name, provenance, SHA-256 and
how authenticity was checked. Check a file with `cargo run -p dumpcheck -- <file>`.

## Public system files

Extracted from the J-Runner-with-Extras V3.4.0-r8 release zip
(`J-Runner-with-Extras.zip`, members read remotely over HTTP Range requests), kept as
`dumps/public/jrunner-V3.4.0-r8/xeBuild__<dir>__<name>`.

| File | Version | SHA-256 | Verdict |
|---|---|---|---|
| `xeBuild/17559/su20076000_00000000` | System update 17559 (PIRS, 11 862 016 bytes) | `8119312192ad3ac41345336c6302a97bc471af2ab6689f04ffe92e9e07bc7c45` | **Proven** |
| `xeBuild/common/ce_1888.bin` | CE bootloader, build 1888 (352 362 bytes) | `d3afd03378f4ce503690a8f228c1f02614a080eaadaae33ddf515ffdda8620db` | **Proven** (against xeBuild) |

### su20076000_00000000

- RSA signature of the PIRS header: **valid** under Microsoft's retail PIRS public key
  (PKCS#1 v1.5, SHA-1 over 0x22C..0x344; key source in `THIRD_PARTY.md`). Only Microsoft
  could have signed it.
- Header SHA-1 (0x32C over 0x344..0xB000): OK. The signed header covers the top hash table hash.
- STFS hash chain: top hash → 17 level-0 tables → all 2 867 data blocks, no mismatch. So every
  byte of the content is covered by the signature.
- Content: 31 flat entries. System files are named `$flash_<name>` (`dash.xex`, `xam.xex`,
  `bootanim.xex`, `hud.xex`, `signin.xex`, fonts, ...), plus `$install_extender.xex`,
  `crl.bin`, `dae.bin` and `xboxupd.bin` (507 872 bytes; presumably the kernel and hypervisor
  update, not opened yet). The `$flash_` names match the `[flashfs]` section of xeBuild's
  `17559/_retail.ini`.

### ce_1888.bin

- Header: magic `CE`, build 0x0760 (1888), flags 0, size field 0x5606A = file length.
- CRC-32 by xeBuild's rule (truncate to the size at 0xC, zero 0x10..0x20): `ff9b60df`,
  equal to the `ce_1888.bin,ff9b60df` line of xeBuild's `17559/_retail.ini`.
- No SHA-1 of CE was found in `cd_1888.bin` or `cd_1942.bin`. The xeBuild CRC is the
  strongest independent check found so far; CE carries no signature of its own. Stronger
  proof would come from the CE inside a NAND dump or from the update's own checks.
