//! XEX2 executables: header, optional headers, security info, decryption,
//! decompression and PE image reconstruction.
//!
//! All integers are big-endian. Layout (offsets from the file start):
//!
//! * `0x00` `"XEX2"`, `0x04` module flags, `0x08` PE data offset,
//!   `0x10` security info offset, `0x14` optional header count, then
//!   `{key, value}` pairs from `0x18`.
//! * Optional header keys end in a size byte: `0x00`/`0x01` carry the value
//!   inline, `0xFF` points to a structure starting with its byte size, any
//!   other value `n` points to `n` dwords.
//! * The security info (at the security offset) holds the image size, the
//!   load address, the encrypted file key at `+0x150` and the page
//!   descriptors from `+0x184`.
//!
//! References: Xenia (BSD-3-Clause, `src/xenia/cpu/xex_module.cc` and
//! `src/xenia/kernel/util/xex2_info.h`) and the Free60 XEX page. See
//! `THIRD_PARTY.md`. The code here is written by us.

use crate::{be16, be32, Error, Result};
use aes::cipher::{block_padding::NoPadding, BlockDecrypt, BlockDecryptMut, KeyInit, KeyIvInit};
use aes::Aes128;
use sha1::{Digest, Sha1};

/// Retail XEX2 master key, as published in Xenia
/// (`xe_xex2_retail_key`, `src/xenia/cpu/xex_module.cc`). Public data.
pub const RETAIL_KEY: [u8; 16] = [
    0x20, 0xB1, 0x85, 0xA5, 0x9D, 0x28, 0xFD, 0xC3, 0x40, 0x58, 0x3F, 0xBB, 0x08, 0x96, 0xBF, 0x91,
];
/// Development kit master key (all zero, `xe_xex2_devkit_key` in Xenia).
pub const DEVKIT_KEY: [u8; 16] = [0; 16];

const KEY_RESOURCE_INFO: u32 = 0x0000_02FF;
const KEY_FILE_FORMAT: u32 = 0x0000_03FF;
const KEY_ORIGINAL_BASE: u32 = 0x0001_0001;
const KEY_ENTRY_POINT: u32 = 0x0001_0100;
const KEY_IMAGE_BASE: u32 = 0x0001_0201;
const KEY_IMPORT_LIBRARIES: u32 = 0x0001_03FF;
const KEY_ORIGINAL_PE_NAME: u32 = 0x0001_83FF;
const KEY_TLS_INFO: u32 = 0x0002_0104;
const KEY_DEFAULT_STACK_SIZE: u32 = 0x0002_0200;
const KEY_SYSTEM_FLAGS: u32 = 0x0003_0000;
const KEY_EXECUTION_INFO: u32 = 0x0004_0006;

const PAGE_DESCRIPTOR_LEN: usize = 0x18;
const SEC_AES_KEY: usize = 0x150;
const SEC_PAGE_COUNT: usize = 0x180;
const SEC_PAGES: usize = 0x184;
/// Image flag: pages are 4 KiB, otherwise 64 KiB.
const IMAGE_PAGE_SIZE_4KB: u32 = 0x1000_0000;
/// Upper bound on the reconstructed image, to reject corrupt headers.
const MAX_IMAGE_SIZE: u32 = 0x1000_0000;

/// Packed version `major(4) minor(4) build(16) qfe(8)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version(pub u32);

impl Version {
    pub fn major(self) -> u32 {
        self.0 >> 28
    }
    pub fn minor(self) -> u32 {
        (self.0 >> 24) & 0xF
    }
    pub fn build(self) -> u32 {
        (self.0 >> 8) & 0xFFFF
    }
    pub fn qfe(self) -> u32 {
        self.0 & 0xFF
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}.{}", self.major(), self.minor(), self.build(), self.qfe())
    }
}

/// Image encryption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encryption {
    None,
    /// AES-128-CBC with a zero IV and the per-file session key.
    Normal,
    Other(u16),
}

/// Image compression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    /// List of `{data, zero}` byte runs.
    Basic,
    /// LZX with SHA-1 chained blocks.
    Normal,
    /// Delta patch (not supported).
    Delta,
    Other(u16),
}

/// The base file format optional header (`0x3FF`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFormat {
    pub encryption: Encryption,
    pub compression: Compression,
    /// Basic compression: `(data_size, zero_size)` runs.
    pub basic_blocks: Vec<(u32, u32)>,
    /// Normal compression: LZX window size in bytes.
    pub window_size: u32,
    /// Normal compression: size and SHA-1 of the first block.
    pub first_block: (u32, [u8; 20]),
}

/// One imported library with its import records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportLibrary {
    pub name: String,
    pub id: u32,
    pub version: Version,
    pub min_version: Version,
    /// Addresses of the import records in the image (thunk table entries).
    pub records: Vec<u32>,
}

/// One named resource of the image (resource info header `0x2FF`): a guest address range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub name: String,
    pub address: u32,
    pub size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsInfo {
    pub slot_count: u32,
    pub raw_data_address: u32,
    pub data_size: u32,
    pub raw_data_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionInfo {
    pub media_id: u32,
    pub version: Version,
    pub base_version: Version,
    pub title_id: u32,
    pub platform: u8,
    pub executable_type: u8,
    pub disc_number: u8,
    pub disc_count: u8,
    pub savegame_id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageDescriptor {
    /// Section type (1 = code, 2 = read-only data, 3 = writable data).
    pub section_type: u8,
    pub page_count: u32,
    pub digest: [u8; 20],
}

/// Security info block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityInfo {
    pub header_size: u32,
    pub image_size: u32,
    pub image_flags: u32,
    pub load_address: u32,
    /// The file key, still encrypted with the master key.
    pub file_key: [u8; 16],
    pub export_table: u32,
    pub region: u32,
    pub allowed_media_types: u32,
    pub pages: Vec<PageDescriptor>,
}

impl SecurityInfo {
    /// Page size in bytes (4 KiB or 64 KiB depending on the image flags).
    pub fn page_size(&self) -> u32 {
        if self.image_flags & IMAGE_PAGE_SIZE_4KB != 0 {
            0x1000
        } else {
            0x10000
        }
    }
}

/// A raw optional header entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptHeader {
    pub key: u32,
    /// Inline value, or file offset of the structure (key low byte >= 2).
    pub value: u32,
}

/// A parsed XEX2 file borrowing its bytes.
pub struct Xex<'a> {
    data: &'a [u8],
    pub module_flags: u32,
    /// File offset of the (possibly encrypted/compressed) PE data.
    pub pe_data_offset: u32,
    pub security_offset: u32,
    pub optional_headers: Vec<OptHeader>,
    pub security: SecurityInfo,
    pub file_format: Option<FileFormat>,
    pub original_pe_name: Option<String>,
    pub entry_point: Option<u32>,
    pub original_base_address: Option<u32>,
    pub image_base_address: Option<u32>,
    pub import_libraries: Vec<ImportLibrary>,
    pub resources: Vec<Resource>,
    pub tls_info: Option<TlsInfo>,
    pub system_flags: Option<u32>,
    pub default_stack_size: Option<u32>,
    pub execution_info: Option<ExecutionInfo>,
}

fn need(d: &[u8], off: usize, len: usize, what: &'static str) -> Result<()> {
    match off.checked_add(len) {
        Some(end) if end <= d.len() => Ok(()),
        _ => Err(Error::Truncated { what }),
    }
}

fn sha1(d: &[u8]) -> [u8; 20] {
    Sha1::digest(d).into()
}

fn c_string(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

impl<'a> Xex<'a> {
    /// Returns true when `data` starts with the `XEX2` magic.
    pub fn detect(data: &[u8]) -> bool {
        data.get(..4) == Some(b"XEX2")
    }

    /// Parses the header, optional headers and security info.
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if !Self::detect(data) {
            return Err(Error::BadMagic);
        }
        need(data, 0, 0x18, "XEX2 header")?;
        let module_flags = be32(data, 4);
        let pe_data_offset = be32(data, 8);
        let security_offset = be32(data, 0x10);
        let count = be32(data, 0x14) as usize;
        if count > 0x400 {
            return Err(Error::Invalid(format!("optional header count {count}")));
        }
        need(data, 0x18, count * 8, "XEX2 optional headers")?;
        let optional_headers: Vec<OptHeader> = (0..count)
            .map(|i| OptHeader { key: be32(data, 0x18 + i * 8), value: be32(data, 0x1C + i * 8) })
            .collect();
        if pe_data_offset as usize > data.len() {
            return Err(Error::Invalid(format!("PE data offset {pe_data_offset:#x} beyond file")));
        }
        let security = Self::parse_security(data, security_offset as usize)?;

        let mut x = Xex {
            data,
            module_flags,
            pe_data_offset,
            security_offset,
            optional_headers,
            security,
            file_format: None,
            original_pe_name: None,
            entry_point: None,
            original_base_address: None,
            image_base_address: None,
            import_libraries: Vec::new(),
            resources: Vec::new(),
            tls_info: None,
            system_flags: None,
            default_stack_size: None,
            execution_info: None,
        };
        x.parse_optional()?;
        Ok(x)
    }

    fn parse_security(d: &[u8], off: usize) -> Result<SecurityInfo> {
        need(d, off, SEC_PAGES, "XEX2 security info")?;
        let s = &d[off..];
        let n = be32(s, SEC_PAGE_COUNT) as usize;
        if n > 0x10000 {
            return Err(Error::Invalid(format!("page descriptor count {n}")));
        }
        need(d, off + SEC_PAGES, n * PAGE_DESCRIPTOR_LEN, "XEX2 page descriptors")?;
        let pages = (0..n)
            .map(|i| {
                let o = SEC_PAGES + i * PAGE_DESCRIPTOR_LEN;
                let v = be32(s, o);
                PageDescriptor {
                    section_type: (v & 0xF) as u8,
                    page_count: v >> 4,
                    digest: s[o + 4..o + 24].try_into().unwrap(),
                }
            })
            .collect();
        Ok(SecurityInfo {
            header_size: be32(s, 0),
            image_size: be32(s, 4),
            image_flags: be32(s, 0x10C),
            load_address: be32(s, 0x110),
            file_key: s[SEC_AES_KEY..SEC_AES_KEY + 16].try_into().unwrap(),
            export_table: be32(s, 0x160),
            region: be32(s, 0x178),
            allowed_media_types: be32(s, 0x17C),
            pages,
        })
    }

    fn opt(&self, key: u32) -> Option<u32> {
        self.optional_headers.iter().find(|h| h.key == key).map(|h| h.value)
    }

    /// Bytes of a structure-valued optional header, `len` bytes long.
    fn opt_struct(&self, key: u32, len: usize, what: &'static str) -> Result<Option<&'a [u8]>> {
        let Some(off) = self.opt(key) else { return Ok(None) };
        let off = off as usize;
        need(self.data, off, len, what)?;
        Ok(Some(&self.data[off..off + len]))
    }

    /// Bytes of a size-prefixed optional header (including the size field).
    fn opt_sized(&self, key: u32, what: &'static str) -> Result<Option<&'a [u8]>> {
        let Some(off) = self.opt(key) else { return Ok(None) };
        let off = off as usize;
        need(self.data, off, 4, what)?;
        let size = be32(self.data, off) as usize;
        need(self.data, off, size.max(4), what)?;
        Ok(Some(&self.data[off..off + size.max(4)]))
    }

    fn parse_optional(&mut self) -> Result<()> {
        self.original_base_address = self.opt(KEY_ORIGINAL_BASE);
        self.entry_point = self.opt(KEY_ENTRY_POINT);
        self.image_base_address = self.opt(KEY_IMAGE_BASE);
        self.system_flags = self.opt(KEY_SYSTEM_FLAGS);
        self.default_stack_size = self.opt(KEY_DEFAULT_STACK_SIZE);

        if let Some(b) = self.opt_sized(KEY_ORIGINAL_PE_NAME, "original PE name")? {
            self.original_pe_name = Some(c_string(&b[4..]));
        }
        if let Some(b) = self.opt_struct(KEY_TLS_INFO, 16, "TLS info")? {
            self.tls_info = Some(TlsInfo {
                slot_count: be32(b, 0),
                raw_data_address: be32(b, 4),
                data_size: be32(b, 8),
                raw_data_size: be32(b, 12),
            });
        }
        if let Some(b) = self.opt_struct(KEY_EXECUTION_INFO, 0x18, "execution info")? {
            self.execution_info = Some(ExecutionInfo {
                media_id: be32(b, 0),
                version: Version(be32(b, 4)),
                base_version: Version(be32(b, 8)),
                title_id: be32(b, 12),
                platform: b[0x10],
                executable_type: b[0x11],
                disc_number: b[0x12],
                disc_count: b[0x13],
                savegame_id: be32(b, 0x14),
            });
        }
        if let Some(b) = self.opt_sized(KEY_FILE_FORMAT, "file format info")? {
            self.file_format = Some(Self::parse_file_format(b)?);
        }
        if let Some(b) = self.opt_sized(KEY_RESOURCE_INFO, "resource info")? {
            self.resources = b[4..]
                .chunks_exact(16)
                .map(|e| Resource { name: c_string(&e[..8]), address: be32(e, 8), size: be32(e, 12) })
                .collect();
        }
        if let Some(b) = self.opt_sized(KEY_IMPORT_LIBRARIES, "import libraries")? {
            self.import_libraries = Self::parse_imports(b)?;
        }
        Ok(())
    }

    fn parse_file_format(b: &[u8]) -> Result<FileFormat> {
        if b.len() < 8 {
            return Err(Error::Truncated { what: "file format info" });
        }
        let encryption = match be16(b, 4) {
            0 => Encryption::None,
            1 => Encryption::Normal,
            v => Encryption::Other(v),
        };
        let compression = match be16(b, 6) {
            0 => Compression::None,
            1 => Compression::Basic,
            2 => Compression::Normal,
            3 => Compression::Delta,
            v => Compression::Other(v),
        };
        let mut ff = FileFormat {
            encryption,
            compression,
            basic_blocks: Vec::new(),
            window_size: 0,
            first_block: (0, [0; 20]),
        };
        match compression {
            Compression::Basic => {
                ff.basic_blocks = b[8..].chunks_exact(8).map(|c| (be32(c, 0), be32(c, 4))).collect();
            }
            Compression::Normal => {
                if b.len() < 8 + 4 + 24 {
                    return Err(Error::Truncated { what: "normal compression info" });
                }
                ff.window_size = be32(b, 8);
                ff.first_block = (be32(b, 12), b[16..36].try_into().unwrap());
            }
            _ => {}
        }
        Ok(ff)
    }

    fn parse_imports(b: &[u8]) -> Result<Vec<ImportLibrary>> {
        if b.len() < 12 {
            return Err(Error::Truncated { what: "import libraries" });
        }
        // Header: total size, size of the name table, number of names. The libraries follow the name
        // table up to the total size; their count is not stored (dash.xex 17559: 2 names, 3 libraries,
        // two of them `xam.xex`).
        let total = (be32(b, 0) as usize).min(b.len());
        let strings_size = be32(b, 4) as usize;
        need(b, 12, strings_size, "import library names")?;
        let names: Vec<String> = b[12..12 + strings_size]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let mut off = 12 + strings_size;
        let mut libs = Vec::new();
        while off + 0x28 <= total {
            let size = be32(b, off) as usize;
            if size < 0x28 {
                return Err(Error::Invalid(format!("import library size {size:#x}")));
            }
            need(b, off, size, "import library")?;
            let e = &b[off..off + size];
            let name_index = be16(e, 0x24) as usize;
            let n = be16(e, 0x26) as usize;
            if 0x28 + n * 4 > size {
                return Err(Error::Invalid("import record count exceeds library size".into()));
            }
            libs.push(ImportLibrary {
                name: names.get(name_index).cloned().unwrap_or_default(),
                id: be32(e, 0x18),
                version: Version(be32(e, 0x1C)),
                min_version: Version(be32(e, 0x20)),
                records: (0..n).map(|i| be32(e, 0x28 + i * 4)).collect(),
            });
            off += size;
        }
        Ok(libs)
    }

    /// Total number of import records over all libraries.
    pub fn import_count(&self) -> usize {
        self.import_libraries.iter().map(|l| l.records.len()).sum()
    }

    /// The raw (encrypted, compressed) PE data following the headers.
    pub fn pe_data(&self) -> &'a [u8] {
        &self.data[self.pe_data_offset as usize..]
    }

    /// Session key: the file key decrypted (AES-128 ECB) with `master`.
    pub fn session_key(&self, master: &[u8; 16]) -> [u8; 16] {
        let cipher = Aes128::new(master.into());
        let mut block = aes::Block::clone_from_slice(&self.security.file_key);
        cipher.decrypt_block(&mut block);
        block.into()
    }

    /// Decrypts, decompresses and lays out the PE image, trying the retail
    /// key and then the development key when the image is encrypted.
    pub fn extract_image(&self) -> Result<Vec<u8>> {
        let ff = self
            .file_format
            .as_ref()
            .ok_or_else(|| Error::Invalid("missing file format info".into()))?;
        match ff.encryption {
            Encryption::None => self.build_image(ff, None),
            Encryption::Normal => {
                let mut last = Error::Invalid("no key tried".into());
                for master in [&RETAIL_KEY, &DEVKIT_KEY] {
                    match self.build_image(ff, Some(self.session_key(master))) {
                        Ok(img) => return Ok(img),
                        Err(e) => last = e,
                    }
                }
                Err(last)
            }
            Encryption::Other(_) => Err(Error::Unsupported("XEX2 encryption type")),
        }
    }

    /// Like [`Xex::extract_image`] with an explicit session key (`None` when
    /// the image is not encrypted).
    pub fn build_image(&self, ff: &FileFormat, session: Option<[u8; 16]>) -> Result<Vec<u8>> {
        let image_size = self.security.image_size;
        if image_size == 0 || image_size > MAX_IMAGE_SIZE {
            return Err(Error::Invalid(format!("image size {image_size:#x}")));
        }
        let image_size = image_size as usize;
        let mut buf = self.pe_data().to_vec();
        if let Some(key) = session {
            decrypt_cbc(&key, &mut buf);
        }
        let image = match ff.compression {
            Compression::None => {
                let mut img = vec![0u8; image_size];
                let n = buf.len().min(image_size);
                img[..n].copy_from_slice(&buf[..n]);
                img
            }
            Compression::Basic => {
                let mut img = vec![0u8; image_size];
                let (mut src, mut dst) = (0usize, 0usize);
                for &(data, zero) in &ff.basic_blocks {
                    let (data, zero) = (data as usize, zero as usize);
                    if src + data > buf.len() || dst + data + zero > image_size {
                        return Err(Error::Invalid("basic compression block overflows".into()));
                    }
                    img[dst..dst + data].copy_from_slice(&buf[src..src + data]);
                    src += data;
                    dst += data + zero;
                }
                img
            }
            Compression::Normal => decompress_normal(ff, &buf, image_size)?,
            Compression::Delta => return Err(Error::Unsupported("delta-compressed XEX2")),
            Compression::Other(_) => return Err(Error::Unsupported("XEX2 compression type")),
        };
        if image.get(..2) != Some(b"MZ") {
            return Err(Error::Invalid("image does not start with MZ (wrong key?)".into()));
        }
        Ok(image)
    }
}

/// AES-128-CBC with a zero IV over whole 16-byte blocks; a trailing partial
/// block is left untouched.
fn decrypt_cbc(key: &[u8; 16], buf: &mut [u8]) {
    let n = buf.len() / 16 * 16;
    let iv = [0u8; 16];
    let dec = cbc::Decryptor::<Aes128>::new(key.into(), (&iv).into());
    // Whole blocks only, so NoPadding cannot fail.
    let _ = dec.decrypt_padded_mut::<NoPadding>(&mut buf[..n]);
}

/// Normal compression: a chain of blocks `{size, sha1 of next}` each holding
/// 16-bit-prefixed LZX chunks (a zero length ends the block), every chunk
/// expanding to 0x8000 bytes except the last.
fn decompress_normal(ff: &FileFormat, buf: &[u8], image_size: usize) -> Result<Vec<u8>> {
    use lzxd::{Lzxd, WindowSize, MAX_CHUNK_SIZE};
    let window = match ff.window_size {
        0x8000 => WindowSize::KB32,
        0x1_0000 => WindowSize::KB64,
        0x2_0000 => WindowSize::KB128,
        0x4_0000 => WindowSize::KB256,
        0x8_0000 => WindowSize::KB512,
        0x10_0000 => WindowSize::MB1,
        0x20_0000 => WindowSize::MB2,
        0x40_0000 => WindowSize::MB4,
        0x80_0000 => WindowSize::MB8,
        0x100_0000 => WindowSize::MB16,
        0x200_0000 => WindowSize::MB32,
        w => return Err(Error::Invalid(format!("LZX window size {w:#x}"))),
    };
    let mut lzx = Lzxd::new(window);
    let mut out = Vec::with_capacity(image_size);
    let (mut size, mut hash) = ff.first_block;
    let mut pos = 0usize;
    let bad = |m: &str| Error::Invalid(format!("normal compression: {m}"));
    while size != 0 {
        let size_us = size as usize;
        if size_us < 24 || pos + size_us > buf.len() {
            return Err(bad("block exceeds the data"));
        }
        let block = &buf[pos..pos + size_us];
        if sha1(block) != hash {
            return Err(bad("block SHA-1 mismatch (wrong key or corrupt data)"));
        }
        let next_size = be32(block, 0);
        let next_hash: [u8; 20] = block[4..24].try_into().unwrap();
        let mut p = 24usize;
        loop {
            if p + 2 > block.len() {
                return Err(bad("chunk header beyond block"));
            }
            let chunk = u16::from_be_bytes([block[p], block[p + 1]]) as usize;
            p += 2;
            if chunk == 0 {
                break;
            }
            if p + chunk > block.len() {
                return Err(bad("chunk beyond block"));
            }
            let remaining = image_size.saturating_sub(out.len());
            if remaining == 0 {
                return Err(bad("more data than the image size"));
            }
            let want = remaining.min(MAX_CHUNK_SIZE);
            let dec = lzx
                .decompress_next(&block[p..p + chunk], want)
                .map_err(|e| bad(&format!("LZX: {e}")))?;
            out.extend_from_slice(dec);
            p += chunk;
        }
        pos += size_us;
        size = next_size;
        hash = next_hash;
    }
    if out.len() != image_size {
        return Err(bad(&format!("decompressed {} bytes, expected {image_size}", out.len())));
    }
    Ok(out)
}

/// One PE section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub raw_size: u32,
    pub raw_offset: u32,
    pub characteristics: u32,
}

/// The few PE header fields needed to describe an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeInfo {
    pub machine: u16,
    pub entry_rva: u32,
    pub image_base: u32,
    pub size_of_image: u32,
    pub sections: Vec<Section>,
}

/// PE machine value for Xbox 360 (PowerPC, big-endian).
pub const MACHINE_POWERPC_BE: u16 = 0x01F2;

/// Parses the PE headers of a reconstructed image. Xbox 360 images store
/// the PE fields big-endian; a little-endian image is accepted too.
pub fn parse_pe(img: &[u8]) -> Result<PeInfo> {
    if img.get(..2) != Some(b"MZ") {
        return Err(Error::BadMagic);
    }
    need(img, 0x3C, 4, "DOS header")?;
    let lfanew_be = be32(img, 0x3C) as usize;
    let lfanew_le = u32::from_le_bytes(img[0x3C..0x40].try_into().unwrap()) as usize;
    let (pe, big) = [(lfanew_be, true), (lfanew_le, false)]
        .into_iter()
        .find(|&(o, _)| img.get(o..o + 4) == Some(b"PE\0\0"))
        .ok_or_else(|| Error::Invalid("no PE signature".into()))?;
    need(img, pe, 24 + 96, "PE headers")?;
    let r16 = |o: usize| {
        let b = [img[pe + o], img[pe + o + 1]];
        if big { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) }
    };
    let r32 = |o: usize| {
        let b: [u8; 4] = img[pe + o..pe + o + 4].try_into().unwrap();
        if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
    };
    let nsec = r16(6) as usize;
    let opt_size = r16(20) as usize;
    let sec_off = pe + 24 + opt_size;
    need(img, sec_off, nsec * 40, "PE section table")?;
    let rd = |o: usize| {
        let b: [u8; 4] = img[o..o + 4].try_into().unwrap();
        if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
    };
    let sections = (0..nsec)
        .map(|i| {
            let o = sec_off + i * 40;
            Section {
                name: c_string(&img[o..o + 8]),
                virtual_size: rd(o + 8),
                virtual_address: rd(o + 12),
                raw_size: rd(o + 16),
                raw_offset: rd(o + 20),
                characteristics: rd(o + 36),
            }
        })
        .collect();
    Ok(PeInfo {
        machine: r16(4),
        entry_rva: r32(24 + 16),
        image_base: r32(24 + 28),
        size_of_image: r32(24 + 56),
        sections,
    })
}

/// Function ranges `(begin, end)` in absolute addresses from the `.pdata`
/// section of a reconstructed image: each 8-byte entry is the begin address
/// and a word packing the prologue length (8 bits), the function length in
/// instructions (22 bits) and two flags. Empty when there is no `.pdata`.
pub fn pdata_ranges(img: &[u8], pe: &PeInfo) -> Vec<(u32, u32)> {
    let Some(sec) = pe.sections.iter().find(|s| s.name == ".pdata") else { return vec![] };
    let start = sec.virtual_address as usize;
    let len = (sec.virtual_size as usize).min(img.len().saturating_sub(start));
    (0..len / 8)
        .filter_map(|i| {
            let o = start + i * 8;
            let begin = be32(img, o);
            let words = (be32(img, o + 4) >> 8) & 0x3f_ffff;
            (begin != 0 && words != 0).then(|| (begin, begin.wrapping_add(words * 4)))
        })
        .collect()
}

/// Exports of a module: `(ordinal, address)` pairs from the export address table that the
/// security info points to (`table` is its absolute address). Empty when the module has none.
/// Layout: 3 magic words (`0x48000000 "HVE" 0x48000000`), module number (2), version (3),
/// image base >> 16, count, first ordinal, then `count` offsets from the image base (0 = unused).
pub fn parse_exports(img: &[u8], image_base: u32, table: u32) -> Vec<(u32, u32)> {
    let Some(o) = table.checked_sub(image_base).map(|o| o as usize) else { return vec![] };
    if o == 0 || o.checked_add(0x2c).is_none_or(|e| e > img.len()) || be32(img, o + 4) != 0x0048_5645 {
        return vec![];
    }
    let base = image_base; // the table repeats the linked address, which is not the load address of the DLLs
    let count = (be32(img, o + 0x24) as usize).min((img.len() - o - 0x2c) / 4);
    let first = be32(img, o + 0x28);
    (0..count)
        .filter_map(|i| {
            let off = be32(img, o + 0x2c + i * 4);
            (off != 0).then(|| (first + i as u32, base.wrapping_add(off)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put32(d: &mut [u8], o: usize, v: u32) {
        d[o..o + 4].copy_from_slice(&v.to_be_bytes());
    }

    /// The header stores the number of names, not of libraries: three libraries, two of them on name 0.
    #[test]
    fn import_libraries_run_to_the_header_end() {
        let names = b"xam.xex\0xboxkrnl.exe\0\0\0\0";
        let lib = |name: u16, recs: &[u32]| {
            let mut e = vec![0u8; 0x28 + 4 * recs.len()];
            let n = e.len() as u32;
            put32(&mut e, 0, n);
            e[0x24..0x26].copy_from_slice(&name.to_be_bytes());
            e[0x26..0x28].copy_from_slice(&(recs.len() as u16).to_be_bytes());
            for (i, r) in recs.iter().enumerate() {
                put32(&mut e, 0x28 + 4 * i, *r);
            }
            e
        };
        let mut b = vec![0u8; 12];
        put32(&mut b, 4, names.len() as u32);
        put32(&mut b, 8, 2);
        b.extend_from_slice(names);
        for l in [lib(0, &[1, 2]), lib(0, &[3]), lib(1, &[4, 5, 6])] {
            b.extend_from_slice(&l);
        }
        let total = b.len() as u32;
        put32(&mut b, 0, total);
        let libs = Xex::parse_imports(&b).unwrap();
        let got: Vec<(&str, usize)> = libs.iter().map(|l| (l.name.as_str(), l.records.len())).collect();
        assert_eq!(got, [("xam.xex", 2), ("xam.xex", 1), ("xboxkrnl.exe", 3)]);
    }

    /// Synthetic big-endian PE: one `.text` section.
    fn synthetic_pe(size: usize) -> Vec<u8> {
        let mut p = vec![0u8; size];
        p[..2].copy_from_slice(b"MZ");
        put32(&mut p, 0x3C, 0x80);
        p[0x80..0x84].copy_from_slice(b"PE\0\0");
        p[0x84..0x86].copy_from_slice(&MACHINE_POWERPC_BE.to_be_bytes());
        p[0x86..0x88].copy_from_slice(&1u16.to_be_bytes());
        p[0x94..0x96].copy_from_slice(&0xE0u16.to_be_bytes());
        put32(&mut p, 0x80 + 24 + 16, 0x1234);
        put32(&mut p, 0x80 + 24 + 28, 0x8200_0000);
        put32(&mut p, 0x80 + 24 + 56, size as u32);
        let s = 0x80 + 24 + 0xE0;
        p[s..s + 5].copy_from_slice(b".text");
        put32(&mut p, s + 8, 0x500);
        put32(&mut p, s + 12, 0x1000);
        put32(&mut p, s + 36, 0x6000_0020);
        p
    }

    /// Builds a XEX2 around `pe_data` with the given file-format blob.
    fn build_xex(pe_data: &[u8], image_size: u32, ff: &[u8], file_key: [u8; 16]) -> Vec<u8> {
        let mut d = vec![0u8; 0x1000];
        d[..4].copy_from_slice(b"XEX2");
        put32(&mut d, 4, 1);
        put32(&mut d, 8, 0x1000);
        put32(&mut d, 0x10, 0x400);
        let mut keys: Vec<(u32, u32)> = Vec::new();
        // File format at 0x200.
        d[0x200..0x200 + ff.len()].copy_from_slice(ff);
        keys.push((KEY_FILE_FORMAT, 0x200));
        keys.push((KEY_ENTRY_POINT, 0x8200_1234));
        keys.push((KEY_IMAGE_BASE, 0x8200_0000));
        // Original PE name at 0x300.
        put32(&mut d, 0x300, 4 + 9);
        d[0x304..0x304 + 8].copy_from_slice(b"test.exe");
        keys.push((KEY_ORIGINAL_PE_NAME, 0x300));
        // Execution info at 0x320.
        put32(&mut d, 0x320 + 12, 0x4D53_0001);
        put32(&mut d, 0x320 + 4, 0x2000_0001);
        keys.push((KEY_EXECUTION_INFO, 0x320));
        // Import libraries at 0x340: names "xam.xex", "xboxkrnl.exe".
        let names = b"xam.xex\0xboxkrnl.exe\0\0\0\0";
        put32(&mut d, 0x344, names.len() as u32);
        put32(&mut d, 0x348, 2);
        d[0x34C..0x34C + names.len()].copy_from_slice(names);
        let mut o = 0x34C + names.len();
        for (idx, n) in [(0u16, 2u16), (1, 1)] {
            put32(&mut d, o, 0x28 + n as u32 * 4);
            put32(&mut d, o + 0x1C, 0x2000_0000 | 0x0010_0000);
            d[o + 0x24..o + 0x26].copy_from_slice(&idx.to_be_bytes());
            d[o + 0x26..o + 0x28].copy_from_slice(&n.to_be_bytes());
            for r in 0..n as usize {
                put32(&mut d, o + 0x28 + r * 4, 0x8200_1000 + (r as u32) * 8);
            }
            o += 0x28 + n as usize * 4;
        }
        put32(&mut d, 0x340, (o - 0x340) as u32);
        keys.push((KEY_IMPORT_LIBRARIES, 0x340));
        put32(&mut d, 0x14, keys.len() as u32);
        for (i, (k, v)) in keys.iter().enumerate() {
            put32(&mut d, 0x18 + i * 8, *k);
            put32(&mut d, 0x1C + i * 8, *v);
        }
        // Security info at 0x400.
        put32(&mut d, 0x404, image_size);
        put32(&mut d, 0x400 + 0x10C, IMAGE_PAGE_SIZE_4KB);
        put32(&mut d, 0x400 + 0x110, 0x8200_0000);
        d[0x400 + SEC_AES_KEY..0x400 + SEC_AES_KEY + 16].copy_from_slice(&file_key);
        put32(&mut d, 0x400 + SEC_PAGE_COUNT, 1);
        put32(&mut d, 0x400 + SEC_PAGES, (2 << 4) | 1);
        d.extend_from_slice(pe_data);
        d
    }

    fn ff_blob(enc: u16, comp: u16, rest: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 8];
        put32(&mut b, 0, 8 + rest.len() as u32);
        b[4..6].copy_from_slice(&enc.to_be_bytes());
        b[6..8].copy_from_slice(&comp.to_be_bytes());
        b.extend_from_slice(rest);
        b
    }

    fn encrypt_cbc(key: &[u8; 16], buf: &mut [u8]) {
        use aes::cipher::BlockEncryptMut;
        let iv = [0u8; 16];
        let enc = cbc::Encryptor::<Aes128>::new(key.into(), (&iv).into());
        let n = buf.len();
        enc.encrypt_padded_mut::<NoPadding>(buf, n).unwrap();
    }

    #[test]
    fn parses_headers() {
        let pe = synthetic_pe(0x2000);
        let x = build_xex(&pe, 0x2000, &ff_blob(0, 0, &[]), [0; 16]);
        let x = Xex::parse(&x).unwrap();
        assert_eq!(x.entry_point, Some(0x8200_1234));
        assert_eq!(x.image_base_address, Some(0x8200_0000));
        assert_eq!(x.original_pe_name.as_deref(), Some("test.exe"));
        assert_eq!(x.execution_info.unwrap().title_id, 0x4D53_0001);
        assert_eq!(x.execution_info.unwrap().version.to_string(), "2.0.0.1");
        assert_eq!(x.import_libraries.len(), 2);
        assert_eq!(x.import_libraries[0].name, "xam.xex");
        assert_eq!(x.import_libraries[0].records.len(), 2);
        assert_eq!(x.import_libraries[1].name, "xboxkrnl.exe");
        assert_eq!(x.import_count(), 3);
        assert_eq!(x.security.image_size, 0x2000);
        assert_eq!(x.security.page_size(), 0x1000);
        assert_eq!(x.security.pages[0].page_count, 2);
        assert_eq!(x.security.pages[0].section_type, 1);
        let ff = x.file_format.as_ref().unwrap();
        assert_eq!((ff.encryption, ff.compression), (Encryption::None, Compression::None));
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Xex::parse(b"XEX1").err(), Some(Error::BadMagic));
        assert!(matches!(Xex::parse(b"XEX2").err(), Some(Error::Truncated { .. })));
    }

    #[test]
    fn plain_image_and_pe() {
        let pe = synthetic_pe(0x2000);
        let x = build_xex(&pe, 0x2000, &ff_blob(0, 0, &[]), [0; 16]);
        let img = Xex::parse(&x).unwrap().extract_image().unwrap();
        assert_eq!(img, pe);
        let info = parse_pe(&img).unwrap();
        assert_eq!(info.machine, MACHINE_POWERPC_BE);
        assert_eq!(info.entry_rva, 0x1234);
        assert_eq!(info.image_base, 0x8200_0000);
        assert_eq!(info.sections.len(), 1);
        assert_eq!(info.sections[0].name, ".text");
        assert_eq!(info.sections[0].virtual_address, 0x1000);
    }

    #[test]
    fn encrypted_basic_compressed_roundtrip() {
        // Two runs: 0x30 data + 0x20 zeros, 0x10 data + 0x30 zeros... laid out
        // in a 0x200-byte image whose first bytes are the MZ header.
        let mut data = vec![0u8; 0x40];
        data[..2].copy_from_slice(b"MZ");
        data[0x30..].fill(0xAB);
        let mut rest = Vec::new();
        for (d, z) in [(0x30u32, 0x10u32), (0x10, 0x1A0)] {
            rest.extend_from_slice(&d.to_be_bytes());
            rest.extend_from_slice(&z.to_be_bytes());
        }
        // Session key chosen directly; file key = AES-ECB-encrypt(retail, session).
        let session = [7u8; 16];
        let mut fk = aes::Block::clone_from_slice(&session);
        use aes::cipher::BlockEncrypt;
        Aes128::new((&RETAIL_KEY).into()).encrypt_block(&mut fk);
        let mut enc = data.clone();
        encrypt_cbc(&session, &mut enc);
        let x = build_xex(&enc, 0x200, &ff_blob(1, 1, &rest), fk.into());
        let x = Xex::parse(&x).unwrap();
        let img = x.extract_image().unwrap();
        assert_eq!(img.len(), 0x200);
        assert_eq!(&img[..2], b"MZ");
        assert_eq!(img[0x40..0x50], [0xAB; 16]);
        assert!(img[0x50..].iter().all(|&b| b == 0));
        assert_eq!(x.file_format.as_ref().unwrap().basic_blocks.len(), 2);
    }

    #[test]
    fn wrong_key_is_detected() {
        let mut data = vec![0u8; 0x40];
        data[..2].copy_from_slice(b"MZ");
        encrypt_cbc(&[9u8; 16], &mut data);
        let x = build_xex(&data, 0x40, &ff_blob(1, 0, &[]), [1; 16]);
        assert!(Xex::parse(&x).unwrap().extract_image().is_err());
    }

    #[test]
    fn normal_compression_checks_hash_chain() {
        // One block holding a single garbage LZX chunk: the hash chain must
        // pass and the LZX stage must then fail cleanly; a bad hash fails
        // earlier.
        let mut block = vec![0u8; 24];
        block.extend_from_slice(&[0, 4, 1, 2, 3, 4, 0, 0]);
        let mut rest = Vec::new();
        rest.extend_from_slice(&0x8000u32.to_be_bytes());
        rest.extend_from_slice(&(block.len() as u32).to_be_bytes());
        rest.extend_from_slice(&sha1(&block));
        let ff = ff_blob(0, 2, &rest);
        let x = build_xex(&block, 0x1000, &ff, [0; 16]);
        let err = Xex::parse(&x).unwrap().extract_image().unwrap_err().to_string();
        assert!(err.contains("LZX") || err.contains("decompressed"), "{err}");
        block[30] ^= 1;
        let x = build_xex(&block, 0x1000, &ff, [0; 16]);
        let err = Xex::parse(&x).unwrap().extract_image().unwrap_err().to_string();
        assert!(err.contains("SHA-1"), "{err}");
    }

    #[test]
    fn version_fields() {
        let v = Version(0x2000_4D2C);
        assert_eq!((v.major(), v.minor(), v.build(), v.qfe()), (2, 0, 0x4D, 0x2C));
    }

    #[test]
    fn rejects_non_pe() {
        assert!(parse_pe(b"MZ").is_err());
        assert!(parse_pe(&[0u8; 100]).is_err());
    }

    /// Real-file check against the executables of a system update package;
    /// run with `cargo test -- --ignored` when the dump is present.
    #[test]
    #[ignore]
    fn real_system_update_executables() {
        use crate::stfs::Package;
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../dumps/public/jrunner-V3.4.0-r8/xeBuild__17559__su20076000_00000000"
        );
        let Ok(data) = std::fs::read(path) else {
            eprintln!("dump not present, skipping");
            return;
        };
        let pkg = Package::parse(&data).unwrap();
        for name in ["$flash_dash.xex", "$flash_xam.xex"] {
            let f = pkg.find_file(name).unwrap().expect(name);
            let bytes = pkg.extract(&f).unwrap();
            let x = Xex::parse(&bytes).unwrap();
            let img = x.extract_image().unwrap();
            assert_eq!(img.len(), x.security.image_size as usize);
            let pe = parse_pe(&img).unwrap();
            assert_eq!(pe.machine, MACHINE_POWERPC_BE);
            assert!(!pe.sections.is_empty());
            assert!(!x.import_libraries.is_empty());
            let entry = x.entry_point.unwrap();
            assert_eq!(entry - x.security.load_address, pe.entry_rva);
        }
    }

    #[test]
    fn export_table_is_parsed() {
        let mut img = vec![0u8; 0x200];
        let t = 0x100;
        for (o, v) in [(0, 0x4800_0000u32), (4, 0x0048_5645), (8, 0x4800_0000), (0x20, 0x8200), (0x24, 3), (0x28, 10), (0x2c, 0x1000), (0x30, 0), (0x34, 0x2000)] {
            put32(&mut img, t + o, v);
        }
        // Module at 0x8200_0000, table at 0x8200_0100: ordinals 10 and 12 exist, 11 does not.
        assert_eq!(parse_exports(&img, 0x8200_0000, 0x8200_0100), vec![(10, 0x8200_1000), (12, 0x8200_2000)]);
        assert!(parse_exports(&img, 0x8200_0000, 0).is_empty());
        assert!(parse_exports(&img, 0x8200_0000, 0x8200_0000).is_empty());
    }
}
