//! STFS packages (`PIRS`, `LIVE`, `CON `): header, volume descriptor, hash
//! tables, file table, and verification (header hash, hash chain, and the
//! RSA signature of `PIRS` headers).
//!
//! All integers are big-endian unless noted. References: the Free60 STFS
//! page, and the open-source `stfschk` tool by emoose
//! (<https://github.com/emoose/xbox-reversing>, BSD-3-Clause), whose
//! hash-table placement rules and signature scheme this module follows.
//!
//! Layout summary (offsets in the package header):
//!
//! * `0x000` magic, `0x004` 0x100-byte signature (LIVE/PIRS)
//! * `0x32C` SHA-1 of `0x344..align(header_size, 0x1000)`
//! * `0x340` header size, `0x344` content type, `0x34C` content size
//! * `0x379` volume descriptor (0x24 bytes)
//! * `0x411` display name (UTF-16BE, 0x80 bytes per locale)
//!
//! Data starts at `align(header_size, 0x1000)` and is made of 0x1000-byte
//! blocks. Hash tables are interleaved with data: one level-0 table per
//! 0xAA data blocks, one level-1 table per 0x70E4, one level-2 table above.
//! Each table is a block holding 0xAA entries of `{sha1[20], status, next[3]}`.

use crate::{be16, be24, be32, be64, le24, Error, Result};
use rsa::{BigUint, Pkcs1v15Sign, RsaPublicKey};
use sha1::{Digest, Sha1};

const BLOCK: usize = 0x1000;
const ENTRIES_PER_TABLE: u32 = 0xAA;
const BLOCKS_PER_L1: u32 = 0x70E4;
const HASH_ENTRY_LEN: usize = 0x18;
const FILE_ENTRY_LEN: usize = 0x40;

/// Offset of the SHA-1 that covers the metadata.
const HEADER_HASH_OFFSET: usize = 0x32C;
/// First byte covered by the header hash.
const HEADER_HASH_START: usize = 0x344;
/// Range hashed for the RSA signature (`0x22C..0x344`).
const SIGNED_RANGE: std::ops::Range<usize> = 0x22C..0x344;

/// Retail PIRS public key as published in `stfschk/XeCrypt.cs`
/// (emoose/xbox-reversing, BSD-3-Clause): a 0x20-qword modulus in
/// `XECRYPT_RSA` layout with public exponent 3. Public data only.
const PIRS_RETAIL_MODULUS_HEX: &str = include_str!("pirs_retail.hex");
const PIRS_RETAIL_EXPONENT: u32 = 3;

/// Parsed package header (the fields useful for identification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub magic: [u8; 4],
    pub header_hash: [u8; 20],
    pub header_size: u32,
    pub content_type: u32,
    pub metadata_version: u32,
    pub content_size: u64,
    pub media_id: u32,
    pub version: u32,
    pub base_version: u32,
    pub title_id: u32,
    pub platform: u8,
    pub executable_type: u8,
    pub disc_number: u8,
    pub disc_in_set: u8,
    /// First-locale display name.
    pub display_name: String,
}

/// STFS volume descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeDescriptor {
    pub size: u8,
    pub block_separation: u8,
    /// Number of file table blocks (little-endian on disk).
    pub file_table_block_count: u16,
    /// First file table block, as a data-block number.
    pub file_table_block_number: u32,
    /// SHA-1 of the top-level hash table.
    pub top_hash_table_hash: [u8; 20],
    pub total_alloc_blocks: u32,
    pub total_unalloc_blocks: u32,
}

impl VolumeDescriptor {
    /// Bit 0 of the block separation: a single copy of every hash table
    /// (read-only format) instead of two.
    pub fn read_only_format(&self) -> bool {
        self.block_separation & 1 != 0
    }
}

/// One entry of the file table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    /// Full path built from the parent chain, `/`-separated.
    pub path: String,
    pub is_directory: bool,
    pub consecutive: bool,
    pub allocated_blocks: u32,
    pub start_block: u32,
    /// Index of the parent directory entry, `0xFFFF` for the root.
    pub parent: u16,
    pub size: u32,
}

/// One hash table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashEntry {
    pub hash: [u8; 20],
    pub status: u8,
    /// Next block of the file chain (24-bit).
    pub next_block: u32,
}

/// Outcome of the header RSA signature check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureVerdict {
    /// The signature verifies against the retail PIRS key.
    Valid,
    /// The signature does not verify.
    Invalid,
    /// No key is known for this package kind (`LIVE`, console-signed).
    NotChecked,
}

/// Result of walking the whole SHA-1 chain.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChainReport {
    /// The top-level table hashes to the volume descriptor value.
    pub top_hash_ok: bool,
    /// Number of tables checked per level (index = level).
    pub tables_checked: [u32; 3],
    /// Bad tables as `(level, table index)`.
    pub bad_tables: Vec<(u8, u32)>,
    pub blocks_checked: u32,
    /// Data blocks whose hash does not match their level-0 entry.
    pub bad_blocks: Vec<u32>,
}

impl ChainReport {
    pub fn is_ok(&self) -> bool {
        self.top_hash_ok && self.bad_tables.is_empty() && self.bad_blocks.is_empty()
    }
}

/// A parsed STFS package borrowing its backing bytes.
pub struct Package<'a> {
    data: &'a [u8],
    pub header: Header,
    pub volume: VolumeDescriptor,
    first_block_offset: usize,
}

fn sha1(data: &[u8]) -> [u8; 20] {
    Sha1::digest(data).into()
}

fn utf16be_string(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

impl<'a> Package<'a> {
    /// Returns true when `data` starts with an STFS magic.
    pub fn detect(data: &[u8]) -> bool {
        matches!(data.get(..4), Some(b"PIRS" | b"LIVE" | b"CON "))
    }

    /// Parses the header and volume descriptor.
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if !Self::detect(data) {
            return Err(Error::BadMagic);
        }
        if data.len() < 0x1000 {
            return Err(Error::Truncated { what: "STFS header" });
        }
        let header_size = be32(data, 0x340);
        if !(0x344..=0x20000).contains(&header_size) {
            return Err(Error::Invalid(format!("header size {header_size:#x}")));
        }
        let first_block_offset = (header_size as usize).div_ceil(BLOCK) * BLOCK;
        if data.len() < first_block_offset {
            return Err(Error::Truncated { what: "STFS metadata" });
        }
        let vd = &data[0x379..0x379 + 0x24];
        let volume = VolumeDescriptor {
            size: vd[0],
            block_separation: vd[2],
            file_table_block_count: u16::from_le_bytes([vd[3], vd[4]]),
            file_table_block_number: le24(vd, 5),
            top_hash_table_hash: vd[8..28].try_into().unwrap(),
            total_alloc_blocks: be32(vd, 28),
            total_unalloc_blocks: be32(vd, 32),
        };
        if volume.size != 0x24 {
            return Err(Error::Invalid(format!("volume descriptor size {:#x}", volume.size)));
        }
        let header = Header {
            magic: data[..4].try_into().unwrap(),
            header_hash: data[HEADER_HASH_OFFSET..HEADER_HASH_OFFSET + 20].try_into().unwrap(),
            header_size,
            content_type: be32(data, 0x344),
            metadata_version: be32(data, 0x348),
            content_size: be64(data, 0x34C),
            media_id: be32(data, 0x354),
            version: be32(data, 0x358),
            base_version: be32(data, 0x35C),
            title_id: be32(data, 0x360),
            platform: data[0x364],
            executable_type: data[0x365],
            disc_number: data[0x366],
            disc_in_set: data[0x367],
            display_name: utf16be_string(&data[0x411..0x411 + 0x80]),
        };
        Ok(Package { data, header, volume, first_block_offset })
    }

    /// Magic as text (`"PIRS"`, `"LIVE"`, `"CON "`).
    pub fn magic_str(&self) -> String {
        String::from_utf8_lossy(&self.header.magic).into_owned()
    }

    /// Verifies the SHA-1 stored at 0x32C over `0x344..align(header_size)`.
    pub fn verify_header_hash(&self) -> bool {
        sha1(&self.data[HEADER_HASH_START..self.first_block_offset]) == self.header.header_hash
    }

    /// Verifies the RSA signature (PKCS#1 v1.5, SHA-1 over `0x22C..0x344`,
    /// signature bytes stored reversed) against the retail PIRS key.
    pub fn verify_signature(&self) -> SignatureVerdict {
        if &self.header.magic != b"PIRS" {
            return SignatureVerdict::NotChecked;
        }
        let key = match pirs_retail_key() {
            Some(k) => k,
            None => return SignatureVerdict::Invalid,
        };
        let mut sig: Vec<u8> = self.data[4..0x104].to_vec();
        sig.reverse();
        let digest = sha1(&self.data[SIGNED_RANGE]);
        match key.verify(Pkcs1v15Sign::new::<Sha1>(), &digest, &sig) {
            Ok(()) => SignatureVerdict::Valid,
            Err(_) => SignatureVerdict::Invalid,
        }
    }

    fn tables_per_group(&self) -> u32 {
        if self.volume.read_only_format() {
            1
        } else {
            2
        }
    }

    /// Backing-block index of a data block (hash tables counted in).
    pub fn backing_data_block(&self, block: u32) -> u32 {
        let t = self.tables_per_group();
        let mut result = block;
        let mut base = ENTRIES_PER_TABLE;
        for _ in 0..3 {
            result += t * ((block + base) / base);
            if block < base {
                break;
            }
            base *= ENTRIES_PER_TABLE;
        }
        result
    }

    /// Backing-block index of the hash table of `level` covering `block`.
    pub fn backing_hash_block(&self, block: u32, level: u8) -> u32 {
        let t = self.tables_per_group();
        let (step0, step1) = if t == 1 { (0xAB, 0x718F) } else { (0xAC, 0x723A) };
        match level {
            0 => {
                let mut num = (block / ENTRIES_PER_TABLE) * step0;
                if block / ENTRIES_PER_TABLE == 0 {
                    return num;
                }
                num += (block / BLOCKS_PER_L1 + 1) * t;
                if block / BLOCKS_PER_L1 == 0 {
                    return num;
                }
                num + t
            }
            1 => {
                let num = (block / BLOCKS_PER_L1) * step1;
                if block / BLOCKS_PER_L1 == 0 {
                    return num + step0;
                }
                num + t
            }
            _ => step1,
        }
    }

    fn backing_block(&self, backing: u32) -> Result<&'a [u8]> {
        let off = self.first_block_offset + backing as usize * BLOCK;
        self.data
            .get(off..off + BLOCK)
            .ok_or(Error::Truncated { what: "STFS block" })
    }

    /// Returns the raw bytes of a data block.
    pub fn data_block(&self, block: u32) -> Result<&'a [u8]> {
        self.backing_block(self.backing_data_block(block))
    }

    fn table_entry(table: &[u8], index: u32) -> HashEntry {
        let o = index as usize * HASH_ENTRY_LEN;
        HashEntry {
            hash: table[o..o + 20].try_into().unwrap(),
            status: table[o + 20],
            next_block: be24(table, o + 21),
        }
    }

    /// Level-0 hash entry of a data block.
    pub fn hash_entry(&self, block: u32) -> Result<HashEntry> {
        let table = self.backing_block(self.backing_hash_block(block, 0))?;
        Ok(Self::table_entry(table, block % ENTRIES_PER_TABLE))
    }

    fn top_level(&self) -> u8 {
        let total = self.volume.total_alloc_blocks;
        if total <= ENTRIES_PER_TABLE {
            0
        } else if total <= BLOCKS_PER_L1 {
            1
        } else {
            2
        }
    }

    /// Walks the whole chain: volume descriptor hash, top table, every
    /// lower table, then every allocated data block. When two copies of
    /// each table exist (not read-only format), the first copy is used.
    pub fn verify_hash_chain(&self) -> Result<ChainReport> {
        let total = self.volume.total_alloc_blocks;
        let top = self.top_level();
        let mut rep = ChainReport::default();

        let top_block = self.backing_block(self.backing_hash_block(0, top))?;
        rep.top_hash_ok = sha1(top_block) == self.volume.top_hash_table_hash;

        // Number of tables per level.
        let n0 = total.div_ceil(ENTRIES_PER_TABLE);
        let n1 = total.div_ceil(BLOCKS_PER_L1);
        let counts = [n0, n1, 1];

        // Level-1 tables are checked by the level-2 table; level-0 tables by
        // level 1 (or by the top hash when level 0 is the top).
        for level in (0..top).rev() {
            for idx in 0..counts[level as usize] {
                let first_block = if level == 0 { idx * ENTRIES_PER_TABLE } else { idx * BLOCKS_PER_L1 };
                let table = self.backing_block(self.backing_hash_block(first_block, level))?;
                let parent_level = level + 1;
                let parent_first = if parent_level == 1 {
                    (idx / ENTRIES_PER_TABLE) * BLOCKS_PER_L1
                } else {
                    0
                };
                let parent = self.backing_block(self.backing_hash_block(parent_first, parent_level))?;
                let entry = Self::table_entry(parent, idx % ENTRIES_PER_TABLE);
                rep.tables_checked[level as usize] += 1;
                if sha1(table) != entry.hash {
                    rep.bad_tables.push((level, idx));
                }
            }
        }

        for block in 0..total {
            let data = self.data_block(block)?;
            let entry = self.hash_entry(block)?;
            rep.blocks_checked += 1;
            if sha1(data) != entry.hash {
                rep.bad_blocks.push(block);
            }
        }
        Ok(rep)
    }

    /// Reads the file table (names, sizes, start blocks, full paths).
    pub fn files(&self) -> Result<Vec<FileEntry>> {
        let mut raw: Vec<FileEntry> = Vec::new();
        let mut block = self.volume.file_table_block_number;
        'blocks: for i in 0..self.volume.file_table_block_count {
            let data = self.data_block(block)?;
            for e in data.chunks_exact(FILE_ENTRY_LEN) {
                let flags = e[0x28];
                let name_len = (flags & 0x3F) as usize;
                if name_len == 0 {
                    break 'blocks;
                }
                raw.push(FileEntry {
                    name: String::from_utf8_lossy(&e[..name_len]).into_owned(),
                    path: String::new(),
                    is_directory: flags & 0x80 != 0,
                    consecutive: flags & 0x40 != 0,
                    allocated_blocks: le24(e, 0x29),
                    start_block: le24(e, 0x2F),
                    parent: be16(e, 0x32),
                    size: be32(e, 0x34),
                });
            }
            if i + 1 < self.volume.file_table_block_count {
                block = self.hash_entry(block)?.next_block;
            }
        }
        for i in 0..raw.len() {
            let mut parts = vec![raw[i].name.clone()];
            let mut p = raw[i].parent;
            let mut guard = 0;
            while p != 0xFFFF {
                let parent = raw
                    .get(p as usize)
                    .ok_or_else(|| Error::Invalid(format!("parent index {p} out of range")))?;
                parts.push(parent.name.clone());
                p = parent.parent;
                guard += 1;
                if guard > 64 {
                    return Err(Error::Invalid("directory loop".into()));
                }
            }
            parts.reverse();
            raw[i].path = parts.join("/");
        }
        Ok(raw)
    }

    /// Looks up a file by full path (`/`-separated, case-sensitive) or by bare name.
    pub fn find_file(&self, name: &str) -> Result<Option<FileEntry>> {
        Ok(self
            .files()?
            .into_iter()
            .find(|f| !f.is_directory && (f.path == name || f.name == name)))
    }

    /// Extracts the contents of a file entry by following its block chain.
    /// Consecutive files occupy consecutive data blocks; others follow the
    /// `next_block` links of the level-0 hash entries. Hash tables
    /// interleaved with data are skipped by [`Package::data_block`].
    pub fn extract(&self, entry: &FileEntry) -> Result<Vec<u8>> {
        if entry.is_directory {
            return Err(Error::Invalid(format!("{} is a directory", entry.path)));
        }
        let size = entry.size as usize;
        let count = size.div_ceil(BLOCK) as u32;
        if count > self.volume.total_alloc_blocks {
            return Err(Error::Invalid(format!("{}: {count} blocks exceed the volume", entry.path)));
        }
        let mut out = Vec::with_capacity(size);
        let mut block = entry.start_block;
        for i in 0..count {
            let data = self.data_block(block)?;
            let take = (size - out.len()).min(BLOCK);
            out.extend_from_slice(&data[..take]);
            if i + 1 < count {
                block = if entry.consecutive {
                    block + 1
                } else {
                    self.hash_entry(block)?.next_block
                };
            }
        }
        Ok(out)
    }
}

fn pirs_retail_key() -> Option<RsaPublicKey> {
    let hex = PIRS_RETAIL_MODULUS_HEX.trim();
    if hex.len() != 512 {
        return None;
    }
    let mut bytes = Vec::with_capacity(256);
    for i in (0..hex.len()).step_by(2) {
        bytes.push(u8::from_str_radix(&hex[i..i + 2], 16).ok()?);
    }
    // Each qword is stored byte-swapped relative to a big-endian number.
    for q in bytes.chunks_exact_mut(8) {
        q.reverse();
    }
    let n = BigUint::from_bytes_be(&bytes);
    RsaPublicKey::new(n, BigUint::from(PIRS_RETAIL_EXPONENT)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a small synthetic package: 3 data blocks (file table is data
    /// block 0), one level-0 table at backing block 0, read-only format.
    fn synthetic() -> Vec<u8> {
        let header_size = 0x1000usize;
        let mut d = vec![0u8; header_size + 4 * BLOCK];
        d[..4].copy_from_slice(b"PIRS");
        d[0x340..0x344].copy_from_slice(&(header_size as u32).to_be_bytes());
        d[0x344..0x348].copy_from_slice(&0xB0000u32.to_be_bytes());
        let name: Vec<u8> = "Test".encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        d[0x411..0x411 + name.len()].copy_from_slice(&name);

        // Data blocks live at backing 1..=3.
        let base = header_size;
        // File table in data block 0: dir "sub" and file "sub/a.bin".
        let ft = base + BLOCK;
        let put = |d: &mut [u8], off: usize, name: &str, flags: u8, parent: u16, size: u32| {
            d[off..off + name.len()].copy_from_slice(name.as_bytes());
            d[off + 0x28] = flags | name.len() as u8;
            d[off + 0x2F] = 1; // start block 1
            d[off + 0x32..off + 0x34].copy_from_slice(&parent.to_be_bytes());
            d[off + 0x34..off + 0x38].copy_from_slice(&size.to_be_bytes());
        };
        put(&mut d, ft, "sub", 0x80, 0xFFFF, 0);
        put(&mut d, ft + 0x40, "a.bin", 0x40, 0, 5000);
        for (i, b) in d[base + 2 * BLOCK..base + 4 * BLOCK].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        // Level-0 table at backing 0.
        for n in 0..3usize {
            let h = sha1(&d[base + (n + 1) * BLOCK..base + (n + 2) * BLOCK]);
            d[base + n * 0x18..base + n * 0x18 + 20].copy_from_slice(&h);
        }
        // Table hash is the top hash.
        let top = sha1(&d[base..base + BLOCK]);
        let v = 0x379;
        d[v] = 0x24;
        d[v + 2] = 1; // read-only: one table copy
        d[v + 3] = 1; // one file table block
        d[v + 8..v + 28].copy_from_slice(&top);
        d[v + 28..v + 32].copy_from_slice(&3u32.to_be_bytes());
        // Header hash.
        let hh = sha1(&d[0x344..header_size]);
        d[0x32C..0x32C + 20].copy_from_slice(&hh);
        d
    }

    #[test]
    fn parses_header_and_volume() {
        let d = synthetic();
        let p = Package::parse(&d).unwrap();
        assert_eq!(p.magic_str(), "PIRS");
        assert_eq!(p.header.display_name, "Test");
        assert_eq!(p.header.content_type, 0xB0000);
        assert_eq!(p.volume.total_alloc_blocks, 3);
        assert!(p.volume.read_only_format());
        assert!(p.verify_header_hash());
    }

    #[test]
    fn lists_files_with_paths() {
        let d = synthetic();
        let files = Package::parse(&d).unwrap().files().unwrap();
        assert_eq!(files.len(), 2);
        assert!(files[0].is_directory);
        assert_eq!(files[1].path, "sub/a.bin");
        assert_eq!(files[1].size, 5000);
    }

    #[test]
    fn chain_ok_then_detects_tampering() {
        let mut d = synthetic();
        let rep = Package::parse(&d).unwrap().verify_hash_chain().unwrap();
        assert!(rep.is_ok(), "{rep:?}");
        assert_eq!(rep.blocks_checked, 3);

        // Flip a byte in data block 2 (backing 3).
        d[0x1000 + 3 * BLOCK + 10] ^= 1;
        let rep = Package::parse(&d).unwrap().verify_hash_chain().unwrap();
        assert_eq!(rep.bad_blocks, vec![2]);
        assert!(rep.top_hash_ok);

        // Flip a byte in the hash table: the top hash breaks.
        let mut d = synthetic();
        d[0x1000 + 5] ^= 1;
        let rep = Package::parse(&d).unwrap().verify_hash_chain().unwrap();
        assert!(!rep.top_hash_ok);
    }

    #[test]
    fn header_hash_detects_tampering() {
        let mut d = synthetic();
        d[0x350] ^= 1;
        assert!(!Package::parse(&d).unwrap().verify_header_hash());
    }

    #[test]
    fn extracts_consecutive_file() {
        let d = synthetic();
        let p = Package::parse(&d).unwrap();
        let f = p.find_file("sub/a.bin").unwrap().unwrap();
        let bytes = p.extract(&f).unwrap();
        assert_eq!(bytes.len(), 5000);
        // Data block 1 and 2 hold the pattern starting at offset 0 of block 1.
        assert_eq!(&bytes[..4], &d[0x1000 + 2 * BLOCK..0x1000 + 2 * BLOCK + 4]);
        assert!(p.extract(&p.files().unwrap()[0]).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(Package::parse(b"XXXX").err(), Some(Error::BadMagic));
        assert!(matches!(Package::parse(b"PIRS").err(), Some(Error::Truncated { .. })));
    }

    #[test]
    fn block_mapping() {
        let d = synthetic();
        let p = Package::parse(&d).unwrap();
        assert_eq!(p.backing_data_block(0), 1);
        assert_eq!(p.backing_data_block(169), 170);
        // Block 170: L0#0, 170 data, L1, L0#1 come first.
        assert_eq!(p.backing_data_block(170), 173);
        assert_eq!(p.backing_hash_block(0, 0), 0);
        assert_eq!(p.backing_hash_block(170, 0), 172);
        assert_eq!(p.backing_hash_block(0, 1), 0xAB);
    }

    #[test]
    fn signature_of_synthetic_is_invalid() {
        let d = synthetic();
        assert_eq!(Package::parse(&d).unwrap().verify_signature(), SignatureVerdict::Invalid);
        let mut d = synthetic();
        d[..4].copy_from_slice(b"LIVE");
        assert_eq!(Package::parse(&d).unwrap().verify_signature(), SignatureVerdict::NotChecked);
    }

    #[test]
    fn pirs_key_loads() {
        let k = pirs_retail_key().expect("key");
        use rsa::traits::PublicKeyParts;
        assert_eq!(k.n().bits(), 2048);
    }

    /// Real-file check; run with `cargo test -- --ignored` when the dump is
    /// present under `dumps/public/`.
    #[test]
    #[ignore]
    fn real_system_update() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../dumps/public/jrunner-V3.4.0-r8/xeBuild__17559__su20076000_00000000"
        );
        let Ok(data) = std::fs::read(path) else {
            eprintln!("dump not present, skipping");
            return;
        };
        let p = Package::parse(&data).unwrap();
        assert!(p.verify_header_hash());
        assert!(p.verify_hash_chain().unwrap().is_ok());
        assert_eq!(p.verify_signature(), SignatureVerdict::Valid);
        assert!(!p.files().unwrap().is_empty());
        for name in ["$flash_dash.xex", "$flash_xam.xex"] {
            let f = p.find_file(name).unwrap().expect(name);
            let bytes = p.extract(&f).unwrap();
            assert_eq!(bytes.len(), f.size as usize);
            assert_eq!(&bytes[..4], b"XEX2");
        }
    }
}
