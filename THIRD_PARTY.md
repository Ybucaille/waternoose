# Third-party material

## stfschk (BSD-3-Clause)

`crates/xex/src/pirs_retail.hex` is the retail PIRS RSA public key as published in
`stfschk/XeCrypt.cs` of <https://github.com/emoose/xbox-reversing>. The STFS layout code in
`crates/xex/src/stfs.rs` is written by us, using `stfschk` as a reference for offsets and the
hash-table formulas.

```
BSD 3-Clause License

Copyright (c) 2019, emoose
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## Xenia (BSD-3-Clause)

`RETAIL_KEY` and `DEVKIT_KEY` in `crates/xex/src/xex2.rs` are the public XEX2 master keys as published in
`xe_xex2_retail_key` / `xe_xex2_devkit_key` of `src/xenia/cpu/xex_module.cc` of
<https://github.com/xenia-project/xenia>. The XEX2 header, security info and compression layouts in
`xex2.rs` are written by us, using `src/xenia/kernel/util/xex2_info.h` and `xex_module.cc` as references.
The opcode tables of `crates/ppc` (`src/table.rs`, `src/lookup.rs`: the set of Xenon instructions, their
extended-opcode decoding and the VMX128 field layouts) follow `src/xenia/cpu/ppc/ppc_opcode_table_gen.cc`,
`ppc_opcode_lookup_gen.cc` and `ppc_decode_data.h`; the decoder, operand model and disassembly text are written by us.
`tools/xenia-tests/fetch.sh` downloads Xenia's `src/xenia/cpu/ppc/testing` (instruction tests used as an oracle by
`crates/recomp/tests/xenia.rs`) into the ignored `target/`; none of those files are committed.

```
Copyright (c) 2015, Ben Vanik.
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:
    * Redistributions of source code must retain the above copyright
      notice, this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above copyright
      notice, this list of conditions and the following disclaimer in the
      documentation and/or other materials provided with the distribution.
    * Neither the name of the project nor the
      names of its contributors may be used to endorse or promote products
      derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR
ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
(INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND
ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## Crates

`aes`, `cbc` and `lzxd` (MIT OR Apache-2.0) are used as dependencies for XEX2 decryption and LZX decompression.
