//! Function address tables of the Direct3D build shared by the boot animation, dash and xam (build 17559;
//! `docs/dashboard.md` section 3). The boot animation's bodies are the reference: each is reduced to a
//! signature (its instruction words with the module-specific parts masked) and looked up in the other module.
//!
//! Masked: the offsets of `b`/`bl` (level 0; level 1 adds `bc`), the immediates of `lis`/`addi`/`ori` that build
//! an address, and the displacements of the loads and stores based on such a register (a global hoisted by `lis`).
//! A function ends at its `.pdata` end; leaf functions have no record and end at the padding after them, the next
//! `.pdata` start or (reference side) the next entry. Small functions that stay ambiguous are told apart by their
//! distance, in functions, from a uniquely matched entry, or by the entries they branch to (`SetRenderTarget` is
//! `b SetRenderTarget_internal`).
//!
//! Launch-era builds (XDK 2135) share no body with the reference: they are looked up by the digests of `xdk2135`.

mod xdk2135;

use recomp::image::Image;
use std::collections::HashMap;
use std::fmt;

/// Direct3D entry points of the reference build (the boot animation, 17559) with their addresses there.
pub const ENTRIES: &[(&str, u32)] = &[
    ("D3DDevice_Release", 0x98021558),
    ("D3DDevice_AcquireThreadOwnership", 0x980215E0),
    ("D3DDevice_ReleaseThreadOwnership", 0x98021620),
    ("D3DDevice_UnbindAll", 0x98021630),
    ("Direct3D_CreateDevice", 0x98021960),
    ("SetRenderState_CullMode", 0x98021D20),
    ("SetRenderState_AlphaTestEnable", 0x98021D80),
    ("SetRenderState_AlphaBlendEnable", 0x98021DB8),
    ("SetRenderState_SrcBlend", 0x98021ED8),
    ("SetRenderState_DestBlend", 0x98021F68),
    ("SetRenderState_AlphaRef", 0x980221E0),
    ("SetRenderState_AlphaFunc", 0x98022240),
    ("SetRenderState_ZEnable", 0x98022448),
    ("SetRenderState_ZWriteEnable", 0x98022488),
    ("SetRenderState_ZFunc", 0x980224B8),
    ("SetRenderState_ColorWriteEnable", 0x980229E8),
    ("SetSamplerState_MinFilter", 0x980235C0),
    ("SetSamplerState_MagFilter", 0x98023768),
    ("SetStreamSource", 0x980240E0),
    ("SetIndices", 0x98024200),
    ("GetRenderTarget", 0x98024290),
    ("GetDepthStencilSurface", 0x980242D8),
    ("SetDepthStencilSurface", 0x98024CD8),
    ("SetRenderTarget", 0x98024FB0),
    ("Texture_Unlock", 0x980250F0),
    ("BaseTexture_GetLevelCount", 0x980268A8),
    ("BaseTexture_GetTailBaseLevel", 0x980268B8),
    ("Texture_GetLevelAddress", 0x980268C0),
    ("CreateTexture", 0x980268E0),
    ("CreateRenderTarget", 0x98026A00),
    ("SetTexture", 0x98026B38),
    ("SetVertexShaderConstantF", 0x98027560),
    ("SetPixelShaderConstantF", 0x98027638),
    ("SetPixelShader", 0x98027748),
    ("SetVertexShader", 0x98027950),
    ("SetVertexDeclaration", 0x98027B68),
    ("CreateVertexDeclaration", 0x98027C70),
    ("CreatePixelShader", 0x98027F38),
    ("CreateVertexShader", 0x98028120),
    ("Device_SyncPresent", 0x980291E8),
    ("Swap", 0x980291F0),
    ("Device_FinishFrame", 0x98029958),
    ("ClearF", 0x9802ABB0),
    ("Clear", 0x9802ACE8),
    ("BeginTiling", 0x9802B038),
    ("EndTiling", 0x9802B3A8),
    ("EndVertices", 0x9802B860),
    ("BeginVertices", 0x9802B870),
    ("DrawVerticesUP", 0x9802BD30),
    ("DrawVertices", 0x9802BD78),
    ("DrawIndexedVertices", 0x9802C190),
    ("Resolve", 0x9802E190),
    ("PersistDisplay", 0x9802E1E0),
    ("CreateVertexBuffer", 0x9802E738),
    ("VertexBuffer_Unlock", 0x9802E800),
    ("CreateIndexBuffer", 0x9802E810),
    ("IndexBuffer_Unlock", 0x9802E8C0),
    ("Resource_Release", 0x9802F3B8),
    ("VertexBuffer_Lock", 0x9802F918),
    ("IndexBuffer_Lock", 0x9802F968),
    ("SetRenderTarget_internal", 0x98024948),
    ("BlockUntilFence", 0x98030058),
    ("BlockUntilIdle", 0x980316E8),
];

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The reference image has no body at that address.
    Reference(String),
    /// No function of the module has the entry's signature.
    NoMatch(String),
    /// Several functions have it.
    Ambiguous(String, Vec<u32>),
    /// The entry is not in the table.
    Unknown(String),
    /// The module does not import `VdGlobalDevice`.
    NoDeviceGlobal(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Reference(n) => write!(f, "{n}: no function body in the reference image"),
            Error::NoMatch(n) => write!(f, "{n}: no function with its signature in the module"),
            Error::Ambiguous(n, a) => {
                write!(f, "{n}: ambiguous signature, candidates")?;
                a.iter().try_for_each(|x| write!(f, " {x:#010x}"))
            }
            Error::Unknown(n) => write!(f, "{n}: not a Direct3D entry"),
            Error::NoDeviceGlobal(m) => write!(f, "{m}: no VdGlobalDevice import"),
        }
    }
}

impl std::error::Error for Error {}

/// Masking strength: 0 masks `b`/`bl` only, 1 also `bc`.
pub type Level = u8;

/// The instruction words of a function with the module-specific parts masked out.
pub fn mask(words: &[u32], level: Level) -> Vec<u32> {
    // Registers currently holding an address built by `lis` (bit per GPR).
    let mut hot: u32 = 0;
    let mut out = Vec::with_capacity(words.len());
    for &w in words {
        let op = w >> 26;
        let rt = (w >> 21) & 31;
        let ra = (w >> 16) & 31;
        let is_hot = |r: u32| hot >> r & 1 != 0;
        let mut m = w;
        match op {
            18 => m &= 0xFC00_0003,
            16 if level >= 1 => m &= 0xFFFF_0003,
            15 if ra == 0 => {
                m &= 0xFFFF_0000; // lis
                hot |= 1 << rt;
            }
            14 | 24 => {
                // addi rt,ra,imm / ori ra,rs,imm: source in `src`, destination in `dst`
                let (src, dst) = if op == 14 { (ra, rt) } else { (rt, ra) };
                if is_hot(src) && !(op == 14 && src == 0) {
                    m &= 0xFFFF_0000;
                    hot |= 1 << dst;
                } else {
                    hot &= !(1 << dst);
                }
            }
            32..=55 | 58 | 62 => {
                // D/DS-form loads and stores
                if ra != 0 && is_hot(ra) {
                    m &= if op >= 58 { 0xFFFF_0003 } else { 0xFFFF_0000 };
                }
                let int_load = matches!(op, 32..=35 | 40..=43 | 46 | 58);
                if int_load {
                    hot &= !(1 << rt);
                }
                if matches!(op, 33 | 35 | 37 | 39 | 41 | 43 | 45 | 53 | 55 | 58 | 62) {
                    hot &= !(1 << ra); // update forms write the base
                }
            }
            // anything else: forget the registers it may write
            _ => hot &= !((1 << rt) | (1 << ra)),
        }
        out.push(m);
    }
    out
}

/// The end of the function starting at `addr`: its `.pdata` end; without a record (leaf functions have none), the
/// first zero word (the padding between functions), the next `.pdata` start or the end of the section.
fn end_of(img: &Image, addr: u32) -> Option<u32> {
    let i = img.pdata.partition_point(|r| r.0 < addr);
    if let Some(&(b, e)) = img.pdata.get(i) {
        if b == addr {
            return Some(e);
        }
    }
    let (_, xe) = img.exec_range(addr)?;
    let limit = img.pdata.get(i).map_or(xe, |r| r.0.min(xe));
    let mut a = addr;
    while a < limit && (a == addr || img.word(a)? != 0) {
        a += 4;
    }
    Some(a)
}

/// True for `blr`, `bctr` and an unconditional `b` (not `bl`): the words after them can start a function.
fn is_terminator(w: u32) -> bool {
    w == 0x4E80_0020 || w == 0x4E80_0420 || (w >> 26 == 18 && w & 1 == 0 && w & 2 == 0)
}

/// Candidate function starts of a module: `.pdata` begins and ends, the executable ranges' starts and every
/// non-zero word that follows a zero word or a terminator.
fn starts(img: &Image) -> Vec<u32> {
    let mut v: Vec<u32> = img.pdata.iter().flat_map(|&(b, e)| [b, e]).collect();
    for &(s, e) in &img.exec {
        v.push(s);
        let mut a = s + 4;
        while a < e {
            let prev = img.word(a - 4);
            if prev.is_some_and(|p| p == 0 || is_terminator(p)) && img.word(a).is_some_and(|w| w != 0) {
                v.push(a);
            }
            a += 4;
        }
    }
    v.retain(|&a| img.exec_range(a).is_some() && img.word(a).is_some_and(|w| w != 0));
    v.sort_unstable();
    v.dedup();
    v
}

fn words(img: &Image, start: u32, end: u32) -> Option<Vec<u32>> {
    (start..end).step_by(4).map(|a| img.word(a)).collect()
}

/// Target of the `b`/`bl` at `at` (relative forms only).
fn branch_target(at: u32, w: u32) -> Option<u32> {
    (w >> 26 == 18 && w & 2 == 0).then(|| at.wrapping_add((((w & 0x03FF_FFFC) as i32) << 6 >> 6) as u32))
}

/// Length in words and digest of the masked body of the function at `addr` (the form of the `xdk2135` table).
pub fn digest(img: &Image, addr: u32) -> Option<(u32, u64)> {
    let w = words(img, addr, end_of(img, addr)?)?;
    Some((w.len() as u32, hash(&mask(&w, 0))))
}

/// Looks the XDK 2135 digests up among `starts` and, if the module is of that build, replaces the results.
fn match_xdk2135(module: &Image, starts: &[u32], found: &mut [(&'static str, Found)], levels: &mut [Level]) -> Build {
    let mut index: HashMap<(u32, u64), Vec<u32>> = HashMap::new();
    for &b in starts {
        if let Some(d) = digest(module, b) {
            index.entry(d).or_default().push(b);
        }
    }
    let hit = |name: &str| xdk2135::DIGESTS.iter().find(|d| d.0 == name).and_then(|d| index.get(&(d.1, d.2)));
    let unique = found.iter().filter(|(n, _)| hit(n).is_some_and(|c| c.len() == 1)).count();
    if unique < xdk2135::DIGESTS.len() / 2 {
        return Build::Xdk17559;
    }
    for ((name, f), level) in found.iter_mut().zip(levels) {
        // What the reference pass left ambiguous here is noise: its bodies are another build's.
        (*f, *level) = match hit(name).map(Vec::as_slice) {
            Some([a]) => (Found::Unique(*a), LEVEL_XDK2135),
            Some(c) => (Found::Ambiguous(c.to_vec()), LEVEL_XDK2135),
            None if matches!(f, Found::Unique(_)) => continue,
            None => (Found::Missing, 0),
        };
    }
    Build::Xdk2135
}

/// [`Table::levels`] value of an entry found by its XDK 2135 digest.
const LEVEL_XDK2135: Level = 4;

/// Result of looking one entry up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Unique(u32),
    Missing,
    Ambiguous(Vec<u32>),
}

/// Which Direct3D library a module links, as the signatures tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    /// The reference (17559) and the builds that share its bodies (21173).
    Xdk17559,
    /// The launch-era library, matched by the digests of `xdk2135`.
    Xdk2135,
}

impl Build {
    /// Whether a module of this build may lack the entry altogether: XDK 2135 titles do not link (or inline) every
    /// entry that was not identified in one of them.
    pub fn may_lack(self, name: &str) -> bool {
        self == Build::Xdk2135 && !xdk2135::DIGESTS.iter().any(|d| d.0 == name)
    }
}

/// The per-module table: one result per entry of [`ENTRIES`].
#[derive(Debug)]
pub struct Table {
    pub module: String,
    pub build: Build,
    pub found: Vec<(&'static str, Found)>,
    /// How each entry matched: 0 or 1 whole body (1 masks `bc` too), 2 or 3 the same cut at the first terminator,
    /// 4 the XDK 2135 digest.
    pub levels: Vec<Level>,
    /// `DEVICE_GLOBAL`: import slot of `VdGlobalDevice`. D3D keeps the device in that kernel variable, so the
    /// device is `**device_global` (the slot holds the variable's address). The bootanim's own constant is a
    /// copy its code makes; this one is the same in every module and read from its imports.
    pub device_global: Option<u32>,
    /// Import slot of `VdGlobalXamDevice`, the second device (xam's, for the Guide).
    pub xam_device_global: Option<u32>,
}

impl Table {
    /// The address of an entry, or the error naming it (missing or ambiguous).
    pub fn get(&self, name: &str) -> Result<u32, Error> {
        match self.found.iter().find(|(n, _)| *n == name) {
            None => Err(Error::Unknown(name.into())),
            Some((_, Found::Unique(a))) => Ok(*a),
            Some((n, Found::Missing)) => Err(Error::NoMatch((*n).into())),
            Some((n, Found::Ambiguous(c))) => Err(Error::Ambiguous((*n).into(), c.clone())),
        }
    }

    /// Addresses of the listed entries, stopping at the first one that is not matched uniquely.
    pub fn require(&self, names: &[&str]) -> Result<Vec<u32>, Error> {
        names.iter().map(|n| self.get(n)).collect()
    }

    pub fn unique_count(&self) -> usize {
        self.found.iter().filter(|(_, f)| matches!(f, Found::Unique(_))).count()
    }

    /// `DEVICE_GLOBAL` or the reason it is unknown.
    pub fn device_global(&self) -> Result<u32, Error> {
        self.device_global.ok_or_else(|| Error::NoDeviceGlobal(self.module.clone()))
    }
}

/// Longest body of the cut-after-a-terminator index, in words.
const SHORT_LIMIT: u32 = 160;

/// FNV-1a over words.
struct Hasher(u64);

impl Default for Hasher {
    fn default() -> Self {
        Hasher(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher {
    fn add(&mut self, w: u32) {
        self.0 = (self.0 ^ u64::from(w)).wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn hash(words: &[u32]) -> u64 {
    let mut h = Hasher::default();
    words.iter().for_each(|&w| h.add(w));
    h.0
}

/// Matches the entries of `reference` (the boot animation) in `module`.
pub fn match_module(reference: &Image, module: &Image) -> Result<Table, Error> {
    let ref_starts = starts(reference);
    let mod_starts = starts(module);
    // Masked bodies of the module's functions (hashed), per level, whole and (`short`) cut after a terminator:
    // leaf functions without `.pdata` that run into each other without padding.
    type Index = [HashMap<u64, Vec<u32>>; 2];
    let (mut index, mut short): (Index, Index) = Default::default();
    for &b in &mod_starts {
        let e = end_of(module, b).unwrap_or(b);
        let raw: Vec<u32> = (0..SHORT_LIMIT).map_while(|k| module.word(b + 4 * k)).take_while(|&w| w != 0).collect();
        for lv in 0..2 {
            let m = mask(&raw, lv as Level);
            let mut h = Hasher::default();
            for (n, &w) in m.iter().enumerate() {
                h.add(w);
                if is_terminator(raw[n]) {
                    short[lv].entry(h.0).or_default().push(b);
                }
            }
            if let Some(w) = words(module, b, e) {
                index[lv].entry(hash(&mask(&w, lv as Level))).or_default().push(b);
            }
        }
    }
    let pos = |v: &[u32], a: u32| v.binary_search(&a).ok();
    let mut found = Vec::new();
    let mut levels = Vec::new();
    for &(name, addr) in ENTRIES {
        // the reference body ends at the next known entry too (the small ones run into each other)
        let next = ENTRIES.iter().map(|e| e.1).filter(|&a| a > addr).min().unwrap_or(u32::MAX);
        let body = end_of(reference, addr)
            .and_then(|e| words(reference, addr, e.min(next)))
            .ok_or_else(|| Error::Reference(name.into()))?;
        let tiny = reference.pdata.binary_search_by_key(&addr, |r| r.0).is_err();
        let (mut f, mut level) = (Found::Missing, 0);
        // whole bodies first, then (for functions without `.pdata`) bodies cut at a terminator: the reference
        // body may run into the next function (no padding) that the module has laid out differently. Longest cut first.
        let cuts: Vec<usize> = if tiny {
            (0..body.len()).filter(|&n| is_terminator(body[n])).map(|n| n + 1).rev().collect()
        } else {
            Vec::new()
        };
        'search: for (ix, base) in [(&index, 0), (&short, 2)] {
            if base == 2 && !tiny {
                continue;
            }
            for lv in 0..2u8 {
                let tries: Vec<&[u32]> = if base == 0 { vec![&body[..]] } else { cuts.iter().map(|&n| &body[..n]).collect() };
                for t in tries {
                    match ix[lv as usize].get(&hash(&mask(t, lv))) {
                        Some(c) if c.len() == 1 => (f, level) = (Found::Unique(c[0]), base + lv),
                        Some(c) => (f, level) = (Found::Ambiguous(c.clone()), base + lv),
                        None => continue,
                    }
                    break 'search;
                }
            }
        }
        found.push((name, f));
        levels.push(level);
    }
    // A small function that only forwards (`b entry`) or calls entries is told apart by its callees: the module's
    // copy must branch, at the same word, to the module's address of the entry the reference branches to.
    let matched: HashMap<u32, u32> = ENTRIES
        .iter()
        .zip(&found)
        .filter_map(|(&(_, ra), (_, f))| if let Found::Unique(m) = f { Some((ra, *m)) } else { None })
        .collect();
    for (&(_, ra), (_, f)) in ENTRIES.iter().zip(found.iter_mut()) {
        let Found::Ambiguous(c) = f.clone() else { continue };
        let Some(end) = end_of(reference, ra) else { continue };
        let calls: Vec<(u32, u32)> = (ra..end)
            .step_by(4)
            .filter_map(|a| Some((a - ra, matched.get(&branch_target(a, reference.word(a)?)?).copied()?)))
            .collect();
        if calls.is_empty() {
            continue;
        }
        let keep: Vec<u32> = c
            .iter()
            .copied()
            .filter(|&m| calls.iter().all(|&(off, t)| module.word(m + off).and_then(|w| branch_target(m + off, w)) == Some(t)))
            .collect();
        match keep[..] {
            [a] => *f = Found::Unique(a),
            [] => {}
            _ => *f = Found::Ambiguous(keep),
        }
    }
    // Small functions (a few instructions) are not unique by their code. Their position relative to a uniquely
    // matched entry (same number of functions apart in both builds) picks the candidate among the ambiguous ones.
    let anchors: Vec<(usize, usize)> = ENTRIES
        .iter()
        .zip(&found)
        .filter_map(|(&(_, ra), (_, f))| match f {
            Found::Unique(ma) => Some((pos(&ref_starts, ra)?, pos(&mod_starts, *ma)?)),
            _ => None,
        })
        .collect();
    for (&(_, ra), (_, f)) in ENTRIES.iter().zip(found.iter_mut()) {
        let Found::Ambiguous(c) = f.clone() else { continue };
        let Some(ri) = pos(&ref_starts, ra) else { continue };
        // the nearest anchors decide
        for d in 1..=6 {
            let mut hits: Vec<u32> = anchors
                .iter()
                .filter(|(r, _)| r.abs_diff(ri) == d)
                .filter_map(|&(r, m)| mod_starts.get((m as isize + ri as isize - r as isize) as usize).copied())
                .filter(|a| c.contains(a))
                .collect();
            hits.sort_unstable();
            hits.dedup();
            if let [a] = hits[..] {
                *f = Found::Unique(a);
            }
            if !hits.is_empty() {
                break;
            }
        }
    }
    let mut build = Build::Xdk17559;
    // Another build of the library altogether: under half of the entries match the reference.
    if found.iter().filter(|(_, f)| matches!(f, Found::Unique(_))).count() < ENTRIES.len() / 2 {
        build = match_xdk2135(module, &mod_starts, &mut found, &mut levels);
    }
    let device_global = import_slot(module, VD_GLOBAL_DEVICE);
    let xam_device_global = import_slot(module, VD_GLOBAL_XAM_DEVICE);
    let t = Table { module: module.module.clone(), build, found, levels, device_global, xam_device_global };
    Ok(t)
}

/// Ordinals of the kernel variables the device pointers live in (`xboxkrnl` exports `VdGlobalDevice` and
/// `VdGlobalXamDevice`).
const VD_GLOBAL_DEVICE: u32 = 0x1be;
const VD_GLOBAL_XAM_DEVICE: u32 = 0x1bf;

/// Address of the import slot of kernel variable `ordinal`: the word that holds the variable's address once the
/// module is loaded (D3D reads the device as `**slot`).
fn import_slot(img: &Image, ordinal: u32) -> Option<u32> {
    let mut v = img.imports.iter().filter(|i| !i.thunk && i.library.starts_with("xboxkrnl") && i.ordinal == ordinal);
    v.next().map(|i| i.addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIS_R11: u32 = 0x3D60_0000; // lis r11, 0
    const LWZ_R3_R11: u32 = 0x806B_0000; // lwz r3, 0(r11)
    const STW_R3_R1: u32 = 0x9061_0000; // stw r3, 0(r1)
    const BL: u32 = 0x4800_0001;

    #[test]
    fn bl_offsets_are_masked() {
        assert_eq!(mask(&[BL | 0x1230], 0), mask(&[BL | 0x45670], 0));
        assert_ne!(mask(&[BL], 0), mask(&[0x4800_0000], 0), "bl and b differ");
    }

    #[test]
    fn global_displacements_are_masked_only_behind_lis() {
        let a = mask(&[LIS_R11 | 0x9807, LWZ_R3_R11 | 0x7954], 0);
        let b = mask(&[LIS_R11 | 0x9201, LWZ_R3_R11 | 0x0F38], 0);
        assert_eq!(a, b);
        // a displacement off a plain register stays: it is a structure offset
        assert_ne!(mask(&[LWZ_R3_R11 | 8], 0), mask(&[LWZ_R3_R11 | 12], 0));
        assert_ne!(mask(&[STW_R3_R1 | 8], 0), mask(&[STW_R3_R1 | 12], 0));
    }

    #[test]
    fn addi_and_ori_of_a_hoisted_lis_are_masked() {
        let addi = 0x3980_0000 | (11 << 16); // addi r12, r11, 0
        let ori = 0x6180_0000 | (12 << 21); // ori r12, r12, 0 (rs = r12)
        let ori = (ori & !(31 << 21 | 31 << 16)) | (11 << 21) | (12 << 16);
        assert_eq!(mask(&[LIS_R11 | 1, addi | 5, ori | 7], 0), mask(&[LIS_R11 | 2, addi | 9, ori | 1], 0));
        // without the lis the immediate is a real constant
        assert_ne!(mask(&[addi | 5], 0), mask(&[addi | 9], 0));
    }

    #[test]
    fn a_register_overwritten_after_lis_is_cold() {
        let li_r11 = 0x3960_0000; // li r11, 0
        let a = mask(&[LIS_R11, li_r11 | 1, LWZ_R3_R11 | 4], 0);
        let b = mask(&[LIS_R11, li_r11 | 1, LWZ_R3_R11 | 8], 0);
        assert_ne!(a, b);
    }

    #[test]
    fn conditional_branches_are_masked_from_level_one() {
        let bne = 0x4082_0010;
        assert_ne!(mask(&[bne], 0), mask(&[bne + 4], 0));
        assert_eq!(mask(&[bne], 1), mask(&[bne + 4], 1));
    }

    fn synthetic(base: u32, words: &[u32]) -> Image {
        Image::from_words(base, words)
    }

    #[test]
    fn function_ends_at_padding_not_at_blr() {
        let blr = 0x4E80_0020;
        // two returns in one function, then padding, then another function
        let img = synthetic(0x8200_0000, &[LWZ_R3_R11, blr, STW_R3_R1, blr, 0, 0, LWZ_R3_R11, blr]);
        assert_eq!(end_of(&img, 0x8200_0000), Some(0x8200_0010));
        assert_eq!(end_of(&img, 0x8200_0018), Some(0x8200_0020));
        // the word after a terminator may start a leaf function too
        assert_eq!(starts(&img), vec![0x8200_0000, 0x8200_0008, 0x8200_0018]);
    }

    #[test]
    fn pdata_end_wins() {
        let blr = 0x4E80_0020;
        let mut img = synthetic(0x8200_0000, &[LWZ_R3_R11, blr, STW_R3_R1, blr]);
        img.pdata = vec![(0x8200_0000, 0x8200_0008), (0x8200_0008, 0x8200_0010)];
        assert_eq!(end_of(&img, 0x8200_0000), Some(0x8200_0008));
        assert_eq!(end_of(&img, 0x8200_0008), Some(0x8200_0010));
    }

    #[test]
    fn errors_name_the_function() {
        let t = Table { module: "m".into(), build: Build::Xdk17559, found: vec![("Swap", Found::Missing)], levels: vec![0], device_global: None, xam_device_global: None };
        assert_eq!(t.get("Swap").unwrap_err().to_string(), "Swap: no function with its signature in the module");
        assert_eq!(t.get("Nope"), Err(Error::Unknown("Nope".into())));
        let t = Table { found: vec![("Clear", Found::Ambiguous(vec![1, 2]))], ..t };
        assert!(t.get("Clear").unwrap_err().to_string().starts_with("Clear: ambiguous"));
    }

    // Real files (`cargo test -p sigs -- --ignored --nocapture`).
    fn load(name: &str, module: &str) -> Image {
        let p = format!("{}/../../dumps/extracted/17559/{name}", env!("CARGO_MANIFEST_DIR"));
        let mut i = Image::from_xex(&std::fs::read(&p).unwrap()).unwrap();
        i.module = module.into();
        i
    }

    fn table(module: &str) -> Table {
        let t = match_module(&load("$flash_bootanim.xex", "bootanim"), &load(&format!("$flash_{module}.xex"), module)).unwrap();
        println!("{module}: {} of {} entries match uniquely", t.unique_count(), t.found.len());
        for (n, f) in &t.found {
            println!("  {n:34} {f:x?}");
        }
        println!("  device slot {:x?}, xam device slot {:x?}", t.device_global, t.xam_device_global);
        t
    }

    fn check(t: &Table, want: &[(&str, u32)]) {
        for &(n, a) in want {
            assert_eq!(t.get(n), Ok(a), "{n}");
        }
    }

    #[test]
    #[ignore = "needs dumps/extracted/17559"]
    fn dash_addresses() {
        let t = table("dash");
        check(
            &t,
            &[
                ("Swap", 0x921A_5AD8),
                ("Device_SyncPresent", 0x921A_5AD0),
                ("Device_FinishFrame", 0x921A_6240),
                ("Clear", 0x921A_D110),
                ("DrawIndexedVertices", 0x921B_9790),
                ("DrawVertices", 0x921B_9378),
                ("DrawVerticesUP", 0x921B_8D50),
                ("Resolve", 0x921A_F870),
                ("PersistDisplay", 0x921B_1CA8),
                ("Direct3D_CreateDevice", 0x921A_4A50),
                ("BlockUntilFence", 0x921A_FF68),
                ("BlockUntilIdle", 0x921B_1780),
            ],
        );
        assert_eq!(t.device_global(), Ok(0x9200_0F3C));
    }

    #[test]
    #[ignore = "needs dumps/extracted/17559"]
    fn xam_addresses() {
        let t = table("xam");
        check(&t, &[("Swap", 0x8184_1890), ("BlockUntilFence", 0x8184_3658), ("BlockUntilIdle", 0x8184_4BA0)]);
        assert_eq!(t.device_global(), Ok(0x815F_09A8));
    }

    #[test]
    #[ignore = "needs dumps/fc3"]
    fn fc3_addresses() {
        // XDK 21173: `CreatePixelShader`, `CreateVertexShader` and `DrawVerticesUP` are inlined in the game
        let p = format!("{}/../../dumps/fc3/Far.Cry.3.EUR.X360-ZTM/default.xex", env!("CARGO_MANIFEST_DIR"));
        let game = Image::from_xex(&std::fs::read(p).unwrap()).unwrap();
        let t = match_module(&load("$flash_bootanim.xex", "bootanim"), &game).unwrap();
        check(&t, &[("Swap", 0x8365_9608), ("SetRenderTarget", 0x8366_2730), ("SetPixelShaderConstantF", 0x8365_DF38)]);
        let missing: Vec<_> = t.found.iter().filter(|(_, f)| *f == Found::Missing).map(|(n, _)| *n).collect();
        assert_eq!(missing, ["CreatePixelShader", "CreateVertexShader", "DrawVerticesUP"]);
    }

    #[test]
    #[ignore = "needs dumps/geometry-wars"]
    fn geometry_wars_addresses() {
        let p = format!("{}/../../dumps/geometry-wars/extracted/default.xex", env!("CARGO_MANIFEST_DIR"));
        let game = Image::from_xex(&std::fs::read(p).unwrap()).unwrap();
        let t = match_module(&load("$flash_bootanim.xex", "bootanim"), &game).unwrap();
        check(
            &t,
            &[
                ("D3DDevice_Release", 0x8203_18C8),
                ("Direct3D_CreateDevice", 0x8203_1920),
                ("SetRenderState_CullMode", 0x8202_DE50),
                ("SetRenderState_AlphaTestEnable", 0x8202_DEC0),
                ("SetRenderState_AlphaBlendEnable", 0x8202_DF08),
                ("SetRenderState_SrcBlend", 0x8202_E040),
                ("SetRenderState_DestBlend", 0x8202_E0D8),
                ("SetRenderState_AlphaRef", 0x8202_E378),
                ("SetRenderState_AlphaFunc", 0x8202_E3E8),
                ("SetRenderState_ZEnable", 0x8202_E540),
                ("SetRenderState_ZWriteEnable", 0x8202_E590),
                ("SetRenderState_ZFunc", 0x8202_E5C8),
                ("SetRenderState_ColorWriteEnable", 0x8202_EBB0),
                ("SetSamplerState_MinFilter", 0x8202_F828),
                ("SetSamplerState_MagFilter", 0x8202_F938),
                ("SetStreamSource", 0x8203_03D8),
                ("GetRenderTarget", 0x8203_0478),
                ("SetDepthStencilSurface", 0x8203_0C60),
                ("BaseTexture_GetLevelCount", 0x8203_5780),
                ("CreateTexture", 0x8203_5998),
                ("CreateRenderTarget", 0x8203_5AB8),
                ("SetTexture", 0x8203_5EA8),
                ("SetPixelShader", 0x8203_3670),
                ("SetVertexShader", 0x8203_39E0),
                ("SetVertexDeclaration", 0x8203_3DC0),
                ("CreateVertexDeclaration", 0x8203_3A48),
                ("CreatePixelShader", 0x8203_3BF8),
                ("CreateVertexShader", 0x8203_3CE8),
                ("Swap", 0x8203_2898),
                ("Clear", 0x8203_24C8),
                ("DrawVertices", 0x8203_0E30),
                ("Resolve", 0x8203_6800),
                ("CreateVertexBuffer", 0x8203_16D8),
                ("VertexBuffer_Unlock", 0x8203_17F8),
                ("Resource_Release", 0x8203_15F0),
                ("VertexBuffer_Lock", 0x8203_1788),
                ("SetRenderTarget_internal", 0x8203_08F8),
                ("BlockUntilFence", 0x8203_82D8),
                ("BlockUntilIdle", 0x8203_8AC8),
            ],
        );
        assert_eq!(t.unique_count(), xdk2135::DIGESTS.len());
        assert_eq!(t.build, Build::Xdk2135);
        assert_eq!(t.device_global(), Ok(0x8200_0514));
    }

    #[test]
    fn only_xdk2135_may_lack_the_entries_without_digest() {
        assert!(Build::Xdk2135.may_lack("DrawIndexedVertices") && Build::Xdk2135.may_lack("ClearF"));
        assert!(!Build::Xdk2135.may_lack("DrawVertices") && !Build::Xdk2135.may_lack("Swap"));
        assert!(!Build::Xdk17559.may_lack("DrawIndexedVertices"));
    }

    #[test]
    fn xdk2135_names_are_entries() {
        for d in xdk2135::DIGESTS {
            assert!(ENTRIES.iter().any(|e| e.0 == d.0), "{}", d.0);
        }
    }

    #[test]
    fn branch_targets_decode_relative_forms_only() {
        assert_eq!(branch_target(0x1000, 0x4BFF_F998), Some(0x1000 - 1640)); // b .-1640
        assert_eq!(branch_target(0x1000, 0x4800_0101), Some(0x1100)); // bl .+256
        assert_eq!(branch_target(0x1000, 0x4800_0102), None); // absolute
        assert_eq!(branch_target(0x1000, 0x4E80_0020), None); // blr
    }

    #[test]
    #[ignore = "needs dumps/extracted/17559"]
    fn the_reference_matches_itself() {
        let r = load("$flash_bootanim.xex", "bootanim");
        let t = match_module(&r, &r).unwrap();
        for (&(n, a), (_, f)) in ENTRIES.iter().zip(&t.found) {
            assert_eq!(*f, Found::Unique(a), "{n}");
        }
        assert_eq!(t.build, Build::Xdk17559);
    }
}
