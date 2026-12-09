//! Device tree, symbolic links and the `Nt*File` family (`docs/dashboard.md` section 2, "Files").
//!
//! `\Device\Flash` (and `\SystemRoot`, a link to it) is the content of the update package, read-only and read straight
//! from its PIRS container; `\Device\CdRom0` is the disc directory of the host when the `game` role mounts one (read-only; absent
//! otherwise); `\Device\Mu*`, `\Device\Mass*` and `\Device\Harddisk0` are absent
//! (`STATUS_NO_SUCH_DEVICE`: a console without a hard drive boots its dashboard). Everything else does not exist.

use crate::sync::{self, lock, new_handle, resolve, STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_SUCCESS};
use runtime::mem;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use xex::stfs::{FileEntry, Package};

pub const STATUS_NO_SUCH_DEVICE: u32 = 0xC000_000E;
pub const STATUS_NO_SUCH_FILE: u32 = 0xC000_000F;
pub const STATUS_END_OF_FILE: u32 = 0xC000_0011;
pub const STATUS_INVALID_INFO_CLASS: u32 = 0xC000_0003;
pub const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
pub const STATUS_OBJECT_PATH_NOT_FOUND: u32 = 0xC000_003A;
pub const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
pub const STATUS_MEDIA_WRITE_PROTECTED: u32 = 0xC000_00A2;
pub const STATUS_NO_MORE_FILES: u32 = 0x8000_0006;
pub const STATUS_NOT_A_DIRECTORY: u32 = 0xC000_0103;
pub const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
pub const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
const STATUS_OBJECT_NAME_COLLISION: u32 = 0xC000_0035;

const FILE_DIRECTORY_FILE: u32 = 1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_OPEN: u32 = 1;
const FILE_OPEN_IF: u32 = 3;
const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_READONLY: u32 = 1;
const ATTR_NORMAL: u32 = 0x80;
/// A fixed time stamp for every file (2005-11-22, the launch of the console), in FILETIME units.
/// Allocation units (4 KB) of the hard disk the title is told about: 20 GB.
const HDD_UNITS: u64 = 20 * 1024 * 1024 * 1024 / 0x1000;
const FILE_TIME: u64 = 127_777_000_000_000_000;

/// Prefix of the flash files in the update package.
const FLASH_PREFIX: &str = "$flash_";

/// Files that belong to the update itself (the installer and its helpers): the package carries them, the console's
/// flash does not. xam starts `systemupdate.xex` when it finds it, so it must not be there.
fn installer_only(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["systemupdate", "updater", "oddupd", "mfgbootlauncher"].iter().any(|p| n.starts_with(p))
}

/// The package behind `\Device\Flash`.
pub struct Flash {
    pkg: Package<'static>,
    entries: Vec<FileEntry>,
    data: Mutex<HashMap<usize, Arc<Vec<u8>>>>,
}

impl Flash {
    /// Opens a PIRS package (the bytes stay mapped for the life of the process).
    pub fn open(bytes: Vec<u8>) -> Result<Flash, String> {
        let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let pkg = Package::parse(bytes).map_err(|e| e.to_string())?;
        let entries = pkg.files().map_err(|e| e.to_string())?;
        Ok(Flash { pkg, entries, data: Mutex::new(HashMap::new()) })
    }

    /// Looks a path up (`\`- or `/`-separated, case-insensitive, relative to the volume root); `""` is the root.
    fn find(&self, rel: &str) -> Option<Node> {
        let rel = rel.trim_matches(['\\', '/']).replace('\\', "/");
        if rel.is_empty() {
            return Some(Node::Dir(None));
        }
        // The package stores the flash files as `$flash_<name>`.
        if installer_only(&rel) {
            return None;
        }
        let stored = format!("{FLASH_PREFIX}{rel}");
        // The update ships some fonts as `<name>.xttp` (same `xttf` format) where dash asks for `<name>.xtt`.
        let alias = format!("{stored}p");
        let is_stored = |e: &FileEntry, n: &str| e.path.eq_ignore_ascii_case(n);
        let i = self.entries.iter().position(|e| is_stored(e, &stored)).or_else(|| {
            if rel.to_ascii_lowercase().ends_with(".xtt") { self.entries.iter().position(|e| is_stored(e, &alias)) } else { None }
        })?;
        Some(if self.entries[i].is_directory { Node::Dir(Some(i)) } else { Node::File(i) })
    }

    fn contents(&self, i: usize) -> Result<Arc<Vec<u8>>, String> {
        let mut m = self.data.lock().unwrap();
        if let Some(d) = m.get(&i) {
            return Ok(d.clone());
        }
        let mut bytes = self.pkg.extract(&self.entries[i]).map_err(|e| e.to_string())?;
        if self.entries[i].path.to_ascii_lowercase().ends_with(".xttp") {
            if let Err(e) = full_font_from_patch(&mut bytes) {
                eprintln!("[fs] {}: kept as a patch font ({e})", self.entries[i].path);
            }
        }
        let d = Arc::new(bytes);
        m.insert(i, d.clone());
        Ok(d)
    }

    /// Children of a directory (`None` = the root), in table order.
    fn children(&self, dir: Option<usize>) -> Vec<usize> {
        let prefix = dir.map(|d| format!("{}/", self.entries[d].path));
        (0..self.entries.len())
            .filter(|&i| {
                let p = &self.entries[i].path;
                match &prefix {
                    None => {
                        !p.contains('/')
                            && p.len() > FLASH_PREFIX.len()
                            && p[..FLASH_PREFIX.len()].eq_ignore_ascii_case(FLASH_PREFIX)
                            && !installer_only(&p[FLASH_PREFIX.len()..])
                    }
                    Some(pre) => p.len() > pre.len() && p[..pre.len()].eq_ignore_ascii_case(pre) && !p[pre.len()..].contains('/'),
                }
            })
            .collect()
    }
}

/// Turns a patch font (`.xttp`) into a font XUI takes for a full one.
///
/// The update carries `xenonclatin` and `xenonjklatin` only as patches of the base fonts (`.xtt`), which live in the
/// console's NAND, a part we do not have. A patch differs from a base font in one field: the 256-byte `xttf` block
/// (the `xttf` table of the font's sfnt, after an 8-byte header) is all zero in a full font, and XUI checks that
/// (f_9222A120, f_9222E620) before it accepts the file as a base. We serve the patch with that block zeroed, so the
/// glyph coverage is the patch's alone (Latin and the ranges it ships), not the whole base font.
///
/// Layout: the first block starts at 0x118 with a zlib stream holding the sfnt directory and small tables, followed
/// by padding; the word at 0x10c is the size of stream plus padding. The stream is inflated, the block cleared and
/// deflated again; it must fit where the original stream was plus its padding.
fn full_font_from_patch(file: &mut [u8]) -> Result<(), String> {
    use flate2::{Compression, Decompress, FlushDecompress, Status};
    const START: usize = 0x118;
    const XTTF_HEADER: usize = 8;
    const XTTF_LEN: usize = 256;
    if file.len() < START + 2 || &file[..4] != b"xttf" {
        return Err("not an xttf file".into());
    }
    let inflated_len = u32::from_be_bytes(file[0x110..0x114].try_into().unwrap()) as usize;
    let mut sfnt = vec![0u8; inflated_len];
    let mut d = Decompress::new(true);
    match d.decompress(&file[START..], &mut sfnt, FlushDecompress::Finish) {
        Ok(Status::StreamEnd) if d.total_out() as usize == inflated_len => {}
        other => return Err(format!("inflate of the first block failed: {other:?}")),
    }
    let used = d.total_in() as usize;
    // Bytes 0x10c.. hold the size of the block (stream and padding up to the next block): free room for the stream.
    let room = (u32::from_be_bytes(file[0x10c..0x110].try_into().unwrap()) as usize).min(file.len() - START);
    let tables = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
    let mut cleared = false;
    for t in 0..tables {
        let e = 12 + t * 16;
        if sfnt.get(e..e + 16).is_none() {
            break;
        }
        if &sfnt[e..e + 4] == b"xttf" {
            let off = u32::from_be_bytes(sfnt[e + 8..e + 12].try_into().unwrap()) as usize;
            let len = u32::from_be_bytes(sfnt[e + 12..e + 16].try_into().unwrap()) as usize;
            let body = off + XTTF_HEADER..(off + XTTF_HEADER + XTTF_LEN).min(off + len);
            sfnt.get_mut(body).ok_or("xttf table out of range")?.fill(0);
            cleared = true;
        }
    }
    if !cleared {
        return Err("no xttf table".into());
    }
    let mut out = Vec::new();
    for level in [9, 6, 1] {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Compression::new(level));
        std::io::Write::write_all(&mut z, &sfnt).map_err(|e| e.to_string())?;
        out = z.finish().map_err(|e| e.to_string())?;
        if out.len() <= room {
            break;
        }
    }
    if out.len() > room {
        return Err(format!("recompressed block ({} bytes) does not fit in {room}", out.len()));
    }
    file[START..START + used.max(out.len())].fill(0);
    file[START..START + out.len()].copy_from_slice(&out);
    Ok(())
}

#[derive(Clone, Copy)]
enum Node {
    Dir(Option<usize>),
    File(usize),
    /// A file or directory of the disc directory on the host (`\Device\CdRom0`).
    Host { dir: bool, size: u64 },
    /// A kernel device with no storage behind it (`\Device\DeviceAuth`): it opens, its controls fail.
    Device,
}

/// Where a path ends up once links are translated.
enum Target {
    Flash(String),
    Disc(String),
    Hdd(String),
    Device,
    NoDevice,
    Missing,
}

#[derive(Default)]
struct Fs {
    flash: Option<Arc<Flash>>,
    /// The disc in the tray: a directory of the host, read-only.
    disc: Option<std::path::PathBuf>,
    /// The console's hard disk (`\Device\Harddisk0\Partition1`): a directory of the host, read and write.
    hdd: Option<std::path::PathBuf>,
    /// Symbolic links: `(name, target)`, matched case-insensitively on a path prefix.
    links: Vec<(String, String)>,
    /// Open files, by the guest address of their file object.
    open: HashMap<u32, OpenFile>,
}

struct OpenFile {
    path: String,
    node: Node,
    pos: u64,
    /// Directory enumeration cursor.
    cursor: usize,
    /// The host file behind a disc or hard disk file.
    host: Option<Arc<std::fs::File>>,
    /// Host path of a hard disk file or directory (what a delete or a rename acts on).
    real: Option<std::path::PathBuf>,
    /// The title asked for the file to go away when its last handle closes.
    delete_on_close: bool,
    /// Listing of a disc directory, taken at its first enumeration: `(name, is_directory, size)`.
    listing: Option<Vec<(String, bool, u64)>>,
}

static FS: Mutex<Option<Fs>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Fs) -> R) -> R {
    let mut g = FS.lock().unwrap();
    f(g.get_or_insert_with(|| Fs { links: vec![("\\SystemRoot".into(), "\\Device\\Flash".into()), ("\\media:".into(), "\\Device\\Flash".into())], ..Default::default() }))
}

/// Mounts the update package at `\Device\Flash`.
pub fn mount_flash(f: Flash) {
    with(|fs| fs.flash = Some(Arc::new(f)));
}

/// Puts the host directory `dir` behind `\Device\CdRom0`: the disc of the tray, read-only.
pub fn mount_disc(dir: &std::path::Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("{}: not a directory (disc)", dir.display()));
    }
    with(|fs| fs.disc = Some(dir.to_path_buf()));
    Ok(())
}

/// Puts the host directory `dir` behind `\Device\Harddisk0\Partition1`: the console's hard disk, writable.
pub fn mount_hdd(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    with(|fs| fs.hdd = Some(dir.to_path_buf()));
    Ok(())
}

/// The host directory behind the hard disk, once mounted.
pub fn hdd_dir() -> Option<std::path::PathBuf> {
    with(|fs| fs.hdd.clone())
}

/// The hard disk device path.
pub const HDD_DEVICE: &str = "\\Device\\Harddisk0\\Partition1";

/// Finds `rel` (a `\`-separated path below the disc root, any case) on the host: `(path, is_directory, size)`.
fn disc_find(root: &std::path::Path, rel: &str) -> Option<(std::path::PathBuf, bool, u64)> {
    let mut p = root.to_path_buf();
    for part in rel.split('\\').filter(|c| !c.is_empty()) {
        if part == "." || part == ".." || part.contains('/') {
            return None;
        }
        let exact = p.join(part);
        p = if exact.exists() {
            exact
        } else {
            std::fs::read_dir(&p).ok()?.flatten().find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(part))?.path()
        };
    }
    let m = std::fs::metadata(&p).ok()?;
    Some((p, m.is_dir(), if m.is_dir() { 0 } else { m.len() }))
}

fn disc_listing(dir: &std::path::Path) -> Vec<(String, bool, u64)> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), m.is_dir(), if m.is_dir() { 0 } else { m.len() }))
        })
        .collect();
    v.sort_by_key(|e| e.0.to_ascii_lowercase());
    v
}

/// Contents of one entry of the mounted package by its stored name (`$flash_hud.xex`).
pub fn flash_file(stored_name: &str) -> Option<Arc<Vec<u8>>> {
    let flash = with(|fs| fs.flash.clone())?;
    let i = flash.entries.iter().position(|e| !e.is_directory && e.path.eq_ignore_ascii_case(stored_name))?;
    flash.contents(i).ok()
}

/// Number of entries of the mounted package (for logs).
pub fn flash_files() -> usize {
    with(|fs| fs.flash.as_ref().map_or(0, |f| f.entries.len()))
}

fn same_prefix(path: &str, prefix: &str) -> bool {
    path.len() >= prefix.len()
        && path.is_char_boundary(prefix.len())
        && path[..prefix.len()].eq_ignore_ascii_case(prefix)
        && (path.len() == prefix.len() || path.as_bytes()[prefix.len()] == b'\\')
}

/// The names a link answers to: a DOS device link (`\??\GAME:`) is also reached as `\GAME:` and `GAME:`, the
/// forms titles build their paths with (`\game:\sound.dat`).
fn link_names(name: &str) -> Vec<&str> {
    let mut v = vec![name];
    for dir in ["\\??\\", "\\System??\\"] {
        if let Some(rest) = name.get(..dir.len()).filter(|d| d.eq_ignore_ascii_case(dir)).map(|_| &name[dir.len()..]) {
            if rest.ends_with(':') {
                v.push(&name[dir.len() - 1..]);
                v.push(rest);
            }
        }
    }
    v
}

/// Applies the link table to a path until no link matches.
pub fn translate(path: &str) -> String {
    let mut p = path.to_string();
    with(|fs| {
        for _ in 0..8 {
            let Some((len, target)) = fs.links.iter().find_map(|(n, t)| link_names(n).into_iter().find(|a| same_prefix(&p, a)).map(|a| (a.len(), t))) else { break };
            p = format!("{target}{}", &p[len..]);
        }
    });
    p
}

fn resolve_path(path: &str) -> Target {
    let p = translate(path);
    if same_prefix(&p, "\\Device\\Flash") {
        return Target::Flash(p["\\Device\\Flash".len()..].to_string());
    }
    for dev in ["\\Device\\CdRom0", "\\Device\\Cdrom0"] {
        if same_prefix(&p, dev) && with(|fs| fs.disc.is_some()) {
            return Target::Disc(p[dev.len()..].to_string());
        }
    }
    if same_prefix(&p, HDD_DEVICE) && with(|fs| fs.hdd.is_some()) {
        return Target::Hdd(p[HDD_DEVICE.len()..].to_string());
    }
    if same_prefix(&p, "\\Device\\DeviceAuth") {
        return Target::Device;
    }
    let lower = p.to_ascii_lowercase();
    if ["\\device\\cdrom", "\\device\\mu", "\\device\\mass", "\\device\\harddisk"].iter().any(|d| lower.starts_with(d)) {
        return Target::NoDevice;
    }
    Target::Missing
}

pub fn create_link(name: &str, target: &str) -> u32 {
    with(|fs| {
        if fs.links.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            return STATUS_OBJECT_NAME_COLLISION;
        }
        fs.links.push((name.to_string(), target.to_string()));
        STATUS_SUCCESS
    })
}

pub fn delete_link(name: &str) -> u32 {
    with(|fs| match fs.links.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) {
        Some(i) => {
            fs.links.remove(i);
            STATUS_SUCCESS
        }
        None => STATUS_OBJECT_NAME_NOT_FOUND,
    })
}

/// Reads a guest `ANSI_STRING` (`u16 length, u16 maximum, u32 buffer`).
pub fn ansi(p: u32) -> String {
    if p == 0 {
        return String::new();
    }
    let (len, buf) = (mem::r16(p) as usize, mem::r32(p + 4));
    String::from_utf8_lossy(&mem::read_bytes(buf, len)).into_owned()
}

fn set_iosb(iosb: u32, status: u32, info: u32) {
    if iosb != 0 {
        mem::w32(iosb, status);
        mem::w32(iosb + 4, info);
    }
}

/// Full path named by an `OBJECT_ATTRIBUTES` (`root, name*, attributes`).
fn object_path(oa: u32) -> String {
    let (root, name) = (mem::r32(oa), ansi(mem::r32(oa + 4)));
    if root == 0 {
        return name;
    }
    let base = resolve(&lock(), root).and_then(|o| with(|fs| fs.open.get(&o).map(|f| f.path.clone()))).unwrap_or_default();
    format!("{}\\{}", base.trim_end_matches('\\'), name.trim_start_matches('\\'))
}

fn locate(path: &str) -> Result<(Option<Arc<Flash>>, Node, String), u32> {
    match resolve_path(path) {
        Target::NoDevice => Err(STATUS_NO_SUCH_DEVICE),
        Target::Missing => Err(STATUS_OBJECT_PATH_NOT_FOUND),
        Target::Device => Ok((None, Node::Device, translate(path))),
        Target::Disc(rel) => {
            let root = with(|fs| fs.disc.clone()).ok_or(STATUS_NO_SUCH_DEVICE)?;
            match disc_find(&root, &rel) {
                Some((_, dir, size)) => Ok((None, Node::Host { dir, size }, translate(path))),
                None => Err(STATUS_OBJECT_NAME_NOT_FOUND),
            }
        }
        Target::Hdd(rel) => {
            let root = with(|fs| fs.hdd.clone()).ok_or(STATUS_NO_SUCH_DEVICE)?;
            match disc_find(&root, &rel) {
                Some((_, dir, size)) => Ok((None, Node::Host { dir, size }, translate(path))),
                None => Err(STATUS_OBJECT_NAME_NOT_FOUND),
            }
        }
        Target::Flash(rel) => {
            let flash = with(|fs| fs.flash.clone()).ok_or(STATUS_NO_SUCH_DEVICE)?;
            match flash.find(&rel) {
                Some(n) => Ok((Some(flash), n, translate(path))),
                None => Err(STATUS_OBJECT_NAME_NOT_FOUND),
            }
        }
    }
}

fn node_attrs(f: Option<&Flash>, n: Node) -> (u32, u64) {
    match (n, f) {
        (Node::Dir(_), _) | (Node::Host { dir: true, .. }, _) => (ATTR_DIRECTORY | ATTR_READONLY, 0),
        (Node::Host { size, .. }, _) => (ATTR_NORMAL | ATTR_READONLY, size),
        (Node::File(i), Some(f)) => (ATTR_NORMAL | ATTR_READONLY, u64::from(f.entries[i].size)),
        _ => (ATTR_NORMAL, 0),
    }
}

/// NtCreateFile / NtOpenFile.
fn open_file(handle_ptr: u32, oa: u32, iosb: u32, disposition: u32, options: u32) -> u32 {
    let path = object_path(oa);
    if let Target::Hdd(rel) = resolve_path(&path) {
        if let Some(root) = with(|fs| fs.hdd.clone()) {
            return open_hdd(handle_ptr, iosb, &root, &rel, translate(&path), disposition, options);
        }
    }
    let st = match locate(&path) {
        Err(e) => e,
        Ok((_, n, full)) => match n {
            _ if disposition != FILE_OPEN && disposition != FILE_OPEN_IF => STATUS_MEDIA_WRITE_PROTECTED,
            Node::File(_) if options & FILE_DIRECTORY_FILE != 0 => STATUS_NOT_A_DIRECTORY,
            Node::Dir(_) if options & FILE_NON_DIRECTORY_FILE != 0 => STATUS_FILE_IS_A_DIRECTORY,
            _ => {
                let obj = mem::sys_alloc(0x20, 0x10);
                sync::init_header(obj, sync::T_NOTIFICATION_EVENT, 1);
                let host = match n {
                    Node::Host { dir: false, .. } => host_file(&full),
                    _ => None,
                };
                with(|fs| fs.open.insert(obj, OpenFile { path: full, node: n, pos: 0, cursor: 0, host, real: None, delete_on_close: false, listing: None }));
                let h = new_handle(&mut lock(), obj);
                mem::w32(handle_ptr, h);
                set_iosb(iosb, STATUS_SUCCESS, 1);
                return STATUS_SUCCESS;
            }
        },
    };
    if std::env::var_os("WN_FSTRACE").is_some() {
        eprintln!("[fs] open {path:?} -> {st:#x}");
    }
    set_iosb(iosb, st, 0);
    st
}

/// The host directory a translated path lives in: `(root, path below it, writable)` for the disc (read-only) or the
/// hard disk (read and write).
fn host_split(full: &str) -> Option<(std::path::PathBuf, String, bool)> {
    if let Some(rel) = disc_rel(full) {
        return with(|fs| fs.disc.clone()).map(|r| (r, rel, false));
    }
    if same_prefix(full, HDD_DEVICE) {
        return with(|fs| fs.hdd.clone()).map(|r| (r, full[HDD_DEVICE.len()..].to_string(), true));
    }
    None
}

/// The host file of a translated disc or hard disk path, opened for reading (and writing on the hard disk).
fn host_file(full: &str) -> Option<Arc<std::fs::File>> {
    let (root, rel, writable) = host_split(full)?;
    let path = disc_find(&root, &rel)?.0;
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(writable);
    o.open(path).ok().map(Arc::new)
}

/// The part of a translated path below the disc device.
fn disc_rel(full: &str) -> Option<String> {
    ["\\Device\\CdRom0", "\\Device\\Cdrom0"].iter().find(|d| same_prefix(full, d)).map(|d| full[d.len()..].to_string())
}

const FILE_SUPERSEDE: u32 = 0;
const FILE_CREATE: u32 = 2;
const FILE_OVERWRITE: u32 = 4;
const FILE_OVERWRITE_IF: u32 = 5;

/// NtCreateFile on the hard disk: every disposition, files and directories, case-insensitive names that keep the
/// case they were created with.
fn open_hdd(handle_ptr: u32, iosb: u32, root: &std::path::Path, rel: &str, full: String, disposition: u32, options: u32) -> u32 {
    let existing = disc_find(root, rel);
    let want_dir = options & FILE_DIRECTORY_FILE != 0;
    let (real, dir, info) = match existing {
        Some((p, is_dir, _)) => {
            if disposition == FILE_CREATE {
                return fail_open(iosb, STATUS_OBJECT_NAME_COLLISION);
            }
            if is_dir && options & FILE_NON_DIRECTORY_FILE != 0 {
                return fail_open(iosb, STATUS_FILE_IS_A_DIRECTORY);
            }
            if !is_dir && want_dir {
                return fail_open(iosb, STATUS_NOT_A_DIRECTORY);
            }
            let mut info = 1;
            if !is_dir && matches!(disposition, FILE_SUPERSEDE | FILE_OVERWRITE | FILE_OVERWRITE_IF) {
                if std::fs::File::create(&p).is_err() {
                    return fail_open(iosb, STATUS_ACCESS_DENIED);
                }
                info = if disposition == FILE_SUPERSEDE { 0 } else { 3 };
            }
            (p, is_dir, info)
        }
        None => {
            if disposition == FILE_OPEN || disposition == FILE_OVERWRITE {
                return fail_open(iosb, STATUS_OBJECT_NAME_NOT_FOUND);
            }
            let parts: Vec<&str> = rel.split('\\').filter(|c| !c.is_empty()).collect();
            let Some((name, parents)) = parts.split_last() else { return fail_open(iosb, STATUS_OBJECT_NAME_NOT_FOUND) };
            if *name == "." || *name == ".." || name.contains('/') {
                return fail_open(iosb, STATUS_OBJECT_NAME_NOT_FOUND);
            }
            let Some((parent, true, _)) = disc_find(root, &parents.join("\\")) else { return fail_open(iosb, STATUS_OBJECT_PATH_NOT_FOUND) };
            let p = parent.join(name);
            let made = if want_dir { std::fs::create_dir(&p) } else { std::fs::File::create(&p).map(|_| ()) };
            if made.is_err() {
                return fail_open(iosb, STATUS_ACCESS_DENIED);
            }
            (p, want_dir, 2)
        }
    };
    let host = if dir { None } else { std::fs::OpenOptions::new().read(true).write(true).open(&real).ok().map(Arc::new) };
    let size = host.as_ref().and_then(|h| h.metadata().ok()).map_or(0, |m| m.len());
    let obj = mem::sys_alloc(0x20, 0x10);
    sync::init_header(obj, sync::T_NOTIFICATION_EVENT, 1);
    with(|fs| fs.open.insert(obj, OpenFile { path: full, node: Node::Host { dir, size }, pos: 0, cursor: 0, host, real: Some(real), delete_on_close: false, listing: None }));
    let h = new_handle(&mut lock(), obj);
    mem::w32(handle_ptr, h);
    set_iosb(iosb, STATUS_SUCCESS, info);
    STATUS_SUCCESS
}

fn fail_open(iosb: u32, st: u32) -> u32 {
    set_iosb(iosb, st, 0);
    st
}

/// Called by NtClose before the handle is dropped.
pub fn closed(obj: u32) {
    crate::xam_content::closed(obj);
    if let Some(f) = with(|fs| fs.open.remove(&obj)) {
        if let (true, Some(p)) = (f.delete_on_close, f.real) {
            let _ = if p.is_dir() { std::fs::remove_dir(&p) } else { std::fs::remove_file(&p) };
        }
    }
}

fn file_of(handle: u32) -> Option<u32> {
    let o = resolve(&lock(), handle)?;
    with(|fs| fs.open.contains_key(&o)).then_some(o)
}

/// NtReadFile(handle, event, apc, apc_ctx, iosb, buffer, length, byte_offset*).
fn read_file(c: &runtime::PPCContext) -> u32 {
    let (handle, event, iosb, buf, len, off_ptr) = (c.arg(3), c.arg(4), c.arg(7), c.arg(8), c.arg(9) as u64, c.arg(10));
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_HANDLE };
    let (node, pos, host) = with(|fs| {
        let f = &fs.open[&obj];
        (f.node, if off_ptr != 0 { mem::r64(off_ptr) } else { f.pos }, f.host.clone())
    });
    if let (Node::Host { size, .. }, Some(file)) = (node, host) {
        let size = file.metadata().map_or(size, |m| m.len());
        let st = if pos >= size {
            set_iosb(iosb, STATUS_END_OF_FILE, 0);
            STATUS_END_OF_FILE
        } else {
            use std::os::unix::fs::FileExt;
            let n = len.min(size - pos) as usize;
            let mut data = vec![0u8; n];
            let got = file.read_at(&mut data, pos).unwrap_or(0);
            if std::env::var_os("WN_FSTRACE").is_some() {
                eprintln!("[fs] read {:?} pos {pos:#x} len {len:#x} -> {buf:#x}..{:#x}", with(|fs| fs.open[&obj].path.clone()), u64::from(buf) + got as u64);
            }
            mem::write_bytes(buf, &data[..got]);
            with(|fs| fs.open.get_mut(&obj).unwrap().pos = pos + got as u64);
            set_iosb(iosb, STATUS_SUCCESS, got as u32);
            STATUS_SUCCESS
        };
        if event != 0 {
            if let Some(e) = resolve(&lock(), event) {
                sync::event_set(e);
            }
        }
        return st;
    }
    let Some(flash) = with(|fs| fs.flash.clone()) else { return STATUS_NO_SUCH_DEVICE };
    let Node::File(i) = node else { return STATUS_INVALID_PARAMETER };
    let data = match flash.contents(i) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[fs] cannot read {}: {e}", flash.entries[i].path);
            set_iosb(iosb, 0xC000_009C, 0);
            return 0xC000_009C; // STATUS_DEVICE_DATA_ERROR
        }
    };
    let size = data.len() as u64;
    let st = if pos >= size {
        set_iosb(iosb, STATUS_END_OF_FILE, 0);
        STATUS_END_OF_FILE
    } else {
        let n = len.min(size - pos);
        if std::env::var_os("WN_FSTRACE").is_some() {
            eprintln!("[fs] read {:?} pos {pos:#x} len {len:#x} -> {buf:#x}..{:#x}", flash.entries[i].path, u64::from(buf) + n);
        }
        mem::write_bytes(buf, &data[pos as usize..(pos + n) as usize]);
        with(|fs| fs.open.get_mut(&obj).unwrap().pos = pos + n);
        set_iosb(iosb, STATUS_SUCCESS, n as u32);
        STATUS_SUCCESS
    };
    if event != 0 {
        if let Some(e) = resolve(&lock(), event) {
            sync::event_set(e);
        }
    }
    st
}

/// NtWriteFile(handle, event, apc, apc_ctx, iosb, buffer, length, byte_offset*): hard disk files only.
fn write_file(c: &runtime::PPCContext) -> u32 {
    let (handle, event, iosb, buf, len, off_ptr) = (c.arg(3), c.arg(4), c.arg(7), c.arg(8), c.arg(9) as usize, c.arg(10));
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_PARAMETER };
    let (host, pos, writable) = with(|fs| {
        let f = &fs.open[&obj];
        (f.host.clone(), if off_ptr != 0 { mem::r64(off_ptr) } else { f.pos }, f.real.is_some())
    });
    let (true, Some(file)) = (writable, host) else { return STATUS_INVALID_PARAMETER }; // read-only files: as the stub did
    use std::os::unix::fs::FileExt;
    let st = match file.write_all_at(&mem::read_bytes(buf, len), pos) {
        Ok(()) => {
            with(|fs| fs.open.get_mut(&obj).unwrap().pos = pos + len as u64);
            set_iosb(iosb, STATUS_SUCCESS, len as u32);
            STATUS_SUCCESS
        }
        Err(_) => {
            set_iosb(iosb, 0xC000_007F, 0); // STATUS_DISK_FULL
            0xC000_007F
        }
    };
    if event != 0 {
        if let Some(e) = resolve(&lock(), event) {
            sync::event_set(e);
        }
    }
    st
}

/// NtDeleteFile(object_attributes*): a hard disk file or empty directory.
fn delete_file(oa: u32) -> u32 {
    let path = object_path(oa);
    let Target::Hdd(rel) = resolve_path(&path) else { return STATUS_SUCCESS }; // nothing else is stored: as the stub did
    let Some(root) = with(|fs| fs.hdd.clone()) else { return STATUS_NO_SUCH_DEVICE };
    match disc_find(&root, &rel) {
        Some((p, is_dir, _)) if !rel.trim_matches('\\').is_empty() => match if is_dir { std::fs::remove_dir(&p) } else { std::fs::remove_file(&p) } {
            Ok(()) => STATUS_SUCCESS,
            Err(_) => STATUS_ACCESS_DENIED,
        },
        Some(_) => STATUS_ACCESS_DENIED,
        None => STATUS_OBJECT_NAME_NOT_FOUND,
    }
}

fn network_open_info(out: u32, attrs: u32, size: u64) {
    for k in 0..4 {
        mem::w64(out + k * 8, FILE_TIME);
    }
    mem::w64(out + 0x20, size.div_ceil(0x1000) * 0x1000);
    mem::w64(out + 0x28, size);
    mem::w32(out + 0x30, attrs);
    mem::w32(out + 0x34, 0);
}

/// NtQueryInformationFile(handle, iosb, info, length, class).
fn query_information(handle: u32, iosb: u32, info: u32, length: u32, class: u32) -> u32 {
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_HANDLE };
    let flash = with(|fs| fs.flash.clone());
    if flash.is_none() && !matches!(with(|fs| fs.open[&obj].node), Node::Host { .. }) {
        return STATUS_NO_SUCH_DEVICE;
    }
    let (node, pos, host, writable) = with(|fs| {
        let f = &fs.open[&obj];
        (f.node, f.pos, f.host.clone(), f.real.is_some())
    });
    let (mut attrs, mut size) = node_attrs(flash.as_deref(), node);
    if let Some(m) = host.and_then(|h| h.metadata().ok()) {
        size = m.len();
    }
    if writable {
        attrs &= !ATTR_READONLY;
    }
    let need = match class {
        4 => 0x28,
        5 => 0x18,
        6 | 14 => 8,
        34 => 0x38,
        _ => return STATUS_INVALID_INFO_CLASS,
    };
    if length < need {
        return 0xC000_0004; // STATUS_INFO_LENGTH_MISMATCH
    }
    match class {
        4 => {
            for k in 0..4 {
                mem::w64(info + k * 8, FILE_TIME);
            }
            mem::w32(info + 0x20, attrs);
        }
        5 => {
            mem::w64(info, size.div_ceil(0x1000) * 0x1000);
            mem::w64(info + 8, size);
            mem::w32(info + 0x10, 1);
            mem::w8(info + 0x14, 0);
            mem::w8(info + 0x15, u8::from(attrs & ATTR_DIRECTORY != 0));
        }
        6 => mem::w64(info, obj as u64),
        14 => mem::w64(info, pos),
        _ => network_open_info(info, attrs, size),
    }
    set_iosb(iosb, STATUS_SUCCESS, need);
    STATUS_SUCCESS
}

/// NtSetInformationFile(handle, iosb, info, length, class): the file position everywhere; on the hard disk also the
/// end of file (20), the allocation (19, ignored), delete on close (13) and rename (10).
fn set_information(handle: u32, iosb: u32, info: u32, class: u32) -> u32 {
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_HANDLE };
    if class == 14 {
        let p = mem::r64(info);
        with(|fs| fs.open.get_mut(&obj).unwrap().pos = p);
        set_iosb(iosb, STATUS_SUCCESS, 0);
        return STATUS_SUCCESS;
    }
    let (host, real) = with(|fs| {
        let f = &fs.open[&obj];
        (f.host.clone(), f.real.clone())
    });
    let Some(real) = real else { return STATUS_MEDIA_WRITE_PROTECTED };
    let st = match class {
        20 => match host.map(|h| h.set_len(mem::r64(info))) {
            Some(Ok(())) => STATUS_SUCCESS,
            _ => STATUS_ACCESS_DENIED,
        },
        19 => STATUS_SUCCESS,
        13 => {
            with(|fs| fs.open.get_mut(&obj).unwrap().delete_on_close = mem::r8(info) != 0);
            STATUS_SUCCESS
        }
        10 => rename_file(obj, &real, info),
        _ => STATUS_INVALID_INFO_CLASS,
    };
    set_iosb(iosb, st, 0);
    st
}

/// FILE_RENAME_INFORMATION (`u8 replace, u32 root, ANSI_STRING name`) on a hard disk file.
fn rename_file(obj: u32, real: &std::path::Path, info: u32) -> u32 {
    let replace = mem::r8(info) != 0;
    let name = ansi(info + 8);
    let target = translate(&name);
    let Some((root, rel, true)) = host_split(&target) else { return STATUS_MEDIA_WRITE_PROTECTED };
    let parts: Vec<&str> = rel.split('\\').filter(|c| !c.is_empty()).collect();
    let Some((last, parents)) = parts.split_last() else { return STATUS_ACCESS_DENIED };
    let Some((parent, true, _)) = disc_find(&root, &parents.join("\\")) else { return STATUS_OBJECT_PATH_NOT_FOUND };
    if let Some((old, _, _)) = disc_find(&root, &rel) {
        if !replace {
            return STATUS_OBJECT_NAME_COLLISION;
        }
        if old != real {
            let _ = if old.is_dir() { std::fs::remove_dir_all(&old) } else { std::fs::remove_file(&old) };
        }
    }
    let to = parent.join(last);
    match std::fs::rename(real, &to) {
        Ok(()) => {
            with(|fs| {
                let f = fs.open.get_mut(&obj).unwrap();
                f.real = Some(to);
                f.path = target;
            });
            STATUS_SUCCESS
        }
        Err(_) => STATUS_ACCESS_DENIED,
    }
}

/// NtQueryFullAttributesFile(object_attributes*, FILE_NETWORK_OPEN_INFORMATION*).
fn query_full_attributes(oa: u32, out: u32) -> u32 {
    let path = object_path(oa);
    if std::env::var_os("WN_FSTRACE").is_some() {
        eprintln!("[fs] attributes of {path:?} -> {:?}", locate(&path).err().map(|e| format!("{e:#x}")));
    }
    match locate(&path) {
        Ok((f, n, _)) => {
            let (attrs, size) = node_attrs(f.as_deref(), n);
            network_open_info(out, attrs, size);
            STATUS_SUCCESS
        }
        Err(e) => e,
    }
}

/// NtQueryVolumeInformationFile(handle, iosb, info, length, class).
fn query_volume(handle: u32, iosb: u32, info: u32, length: u32, class: u32) -> u32 {
    let on_hdd = file_of(handle).is_some_and(|o| with(|fs| fs.open[&o].real.is_some()));
    let flash_size = with(|fs| fs.flash.as_ref().map_or(0, |f| f.entries.iter().map(|e| u64::from(e.size)).sum::<u64>()));
    match class {
        3 if length >= 0x18 => {
            // The hard disk reports a 20 GB drive with 16 GB free (the title checks for room before saving).
            mem::w64(info, if on_hdd { HDD_UNITS } else { flash_size.div_ceil(0x1000) });
            mem::w64(info + 8, if on_hdd { HDD_UNITS * 4 / 5 } else { 0 });
            mem::w32(info + 0x10, 1);
            mem::w32(info + 0x14, 0x1000);
            set_iosb(iosb, STATUS_SUCCESS, 0x18);
        }
        4 if length >= 8 => {
            mem::w32(info, 7); // FILE_DEVICE_DISK
            mem::w32(info + 4, 1); // removable media flag cleared, read-only below
            set_iosb(iosb, STATUS_SUCCESS, 8);
        }
        5 if length >= 0x10 => {
            mem::w32(info, 0x3); // case preserved, case-sensitive search
            mem::w32(info + 4, 255);
            let name = b"STFS";
            mem::w32(info + 8, name.len() as u32);
            mem::write_bytes(info + 0xC, name);
            set_iosb(iosb, STATUS_SUCCESS, 0x10);
        }
        3..=5 => return 0xC000_0004,
        _ => return STATUS_INVALID_INFO_CLASS,
    }
    STATUS_SUCCESS
}

/// NtQueryDirectoryFile(handle, event, apc, apc_ctx, iosb, info, length, class, name*, restart).
fn query_directory(c: &runtime::PPCContext) -> u32 {
    let (handle, iosb, info, length, class, filter, restart) = (c.arg(3), c.arg(7), c.arg(8), c.arg(9), c.arg(10), c.arg(11), c.arg(12));
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_HANDLE };
    let node = with(|fs| fs.open[&obj].node);
    if class != 1 && class != 12 {
        return STATUS_INVALID_INFO_CLASS;
    }
    // The entries of the directory as `(name shown, is_directory, size)`, flash or disc.
    let kids: Vec<(String, bool, u64)> = match node {
        Node::Dir(dir) => {
            let Some(flash) = with(|fs| fs.flash.clone()) else { return STATUS_NO_SUCH_DEVICE };
            flash
                .children(dir)
                .into_iter()
                .map(|k| {
                    let e = &flash.entries[k];
                    let shown = e.name.get(FLASH_PREFIX.len()..).filter(|_| dir.is_none()).unwrap_or(&e.name).to_string();
                    (shown, e.is_directory, if e.is_directory { 0 } else { u64::from(e.size) })
                })
                .collect()
        }
        Node::Host { dir: true, .. } => {
            let cached = with(|fs| fs.open[&obj].listing.clone());
            match cached {
                Some(l) => l,
                None => {
                    let path = with(|fs| fs.open[&obj].path.clone());
                    let l = match host_split(&path) {
                        Some((root, rel, _)) => disc_find(&root, &rel).map(|d| disc_listing(&d.0)).unwrap_or_default(),
                        None => Vec::new(),
                    };
                    with(|fs| fs.open.get_mut(&obj).unwrap().listing = Some(l.clone()));
                    l
                }
            }
        }
        _ => return STATUS_NOT_A_DIRECTORY,
    };
    let want = (filter != 0).then(|| ansi(filter)).filter(|s| !s.is_empty() && s != "*");
    let mut cur = with(|fs| {
        let f = fs.open.get_mut(&obj).unwrap();
        if restart & 0xff != 0 {
            f.cursor = 0;
        }
        f.cursor
    });
    while cur < kids.len() {
        let (shown, is_dir, fsize) = &kids[cur];
        let ok = want.as_ref().is_none_or(|w| shown.eq_ignore_ascii_case(w));
        cur += 1;
        if !ok {
            continue;
        }
        let hdr = if class == 1 { 0x40 } else { 0x0C };
        let need = hdr + shown.len() as u32;
        if length < need {
            return STATUS_BUFFER_OVERFLOW;
        }
        mem::fill(info, 0, need as usize);
        if class == 1 {
            for k in 0..4 {
                mem::w64(info + 8 + k * 8, FILE_TIME);
            }
            let ro = if with(|fs| fs.open[&obj].real.is_some()) { 0 } else { ATTR_READONLY };
            let attrs = if *is_dir { ATTR_DIRECTORY | ro } else { ATTR_NORMAL | ro };
            let size = *fsize;
            mem::w64(info + 0x28, size);
            mem::w64(info + 0x30, size.div_ceil(0x1000) * 0x1000);
            mem::w32(info + 0x38, attrs);
            mem::w32(info + 0x3C, shown.len() as u32);
        } else {
            mem::w32(info + 8, shown.len() as u32);
        }
        mem::write_bytes(info + hdr, shown.as_bytes());
        with(|fs| fs.open.get_mut(&obj).unwrap().cursor = cur);
        set_iosb(iosb, STATUS_SUCCESS, need);
        return STATUS_SUCCESS;
    }
    with(|fs| fs.open.get_mut(&obj).unwrap().cursor = cur);
    set_iosb(iosb, STATUS_NO_MORE_FILES, 0);
    STATUS_NO_MORE_FILES
}

/// NtOpenSymbolicLinkObject(handle*, object_attributes*): the handle names a link of the table.
fn open_link(handle_ptr: u32, oa: u32) -> u32 {
    let name = object_path(oa);
    if std::env::var_os("WN_FSTRACE").is_some() {
        eprintln!("[fs] open link {name:?}");
    }
    let Some(full) = with(|fs| fs.links.iter().find(|(n, _)| n.eq_ignore_ascii_case(&name)).map(|(n, _)| n.clone())) else {
        return STATUS_OBJECT_NAME_NOT_FOUND;
    };
    let obj = mem::sys_alloc(0x20, 0x10);
    sync::init_header(obj, sync::T_NOTIFICATION_EVENT, 1);
    with(|fs| fs.open.insert(obj, OpenFile { path: full, node: Node::Device, pos: 0, cursor: 0, host: None, real: None, delete_on_close: false, listing: None }));
    let h = new_handle(&mut lock(), obj);
    mem::w32(handle_ptr, h);
    STATUS_SUCCESS
}

/// NtQuerySymbolicLinkObject(handle, ANSI_STRING* target, ULONG* length): the target one link deep.
fn query_link(handle: u32, out: u32, len_ptr: u32) -> u32 {
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_HANDLE };
    let name = with(|fs| fs.open[&obj].path.clone());
    let Some(target) = with(|fs| fs.links.iter().find(|(n, _)| *n == name).map(|(_, t)| t.clone())) else { return STATUS_OBJECT_NAME_NOT_FOUND };
    if len_ptr != 0 {
        mem::w32(len_ptr, target.len() as u32);
    }
    if out == 0 || (mem::r16(out + 2) as usize) < target.len() {
        return 0xC000_0023; // STATUS_BUFFER_TOO_SMALL
    }
    mem::write_bytes(mem::r32(out + 4), target.as_bytes());
    mem::w16(out, target.len() as u16);
    STATUS_SUCCESS
}

/// RtlUnicodeStringToAnsiString(ANSI_STRING* dest, UNICODE_STRING* src, BOOLEAN allocate): code points above 0xFF
/// become `?`.
fn unicode_to_ansi(dest: u32, src: u32, allocate: bool) -> u32 {
    let n = (mem::r16(src) / 2) as usize;
    let buf = mem::r32(src + 4);
    let bytes: Vec<u8> = (0..n).map(|i| u8::try_from(mem::r16(buf + 2 * i as u32)).unwrap_or(b'?')).collect();
    if allocate {
        let p = mem::sys_alloc(n as u32 + 1, 1);
        mem::w16(dest + 2, n as u16 + 1);
        mem::w32(dest + 4, p);
    } else if (mem::r16(dest + 2) as usize) < n {
        return 0xC000_0023;
    }
    mem::write_bytes(mem::r32(dest + 4), &bytes);
    mem::w16(dest, n as u16);
    if (mem::r16(dest + 2) as usize) > n {
        mem::w8(mem::r32(dest + 4) + n as u32, 0);
    }
    STATUS_SUCCESS
}

crate::exports! { EXPORTS;
    0x00e0, xboxkrnl_00e0, "NtOpenSymbolicLinkObject", |c| { let r = open_link(c.arg(3), c.arg(4)); c.ret(r) };
    0x00ec, xboxkrnl_00ec, "NtQuerySymbolicLinkObject", |c| { let r = query_link(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x0142, xboxkrnl_0142, "RtlUnicodeStringToAnsiString", |c| { let r = unicode_to_ansi(c.arg(3), c.arg(4), c.arg(5) & 0xff != 0); c.ret(r) };
    0x00d2, xboxkrnl_00d2, "NtCreateFile", |c| {
        // handle*, access, object_attributes*, iosb*, allocation*, attributes, share, disposition, options
        let r = open_file(c.arg(3), c.arg(5), c.arg(6), c.arg(10), c.arg(11));
        c.ret(r)
    };
    0x00df, xboxkrnl_00df, "NtOpenFile", |c| {
        // handle*, access, object_attributes*, iosb*, share, options
        let r = open_file(c.arg(3), c.arg(5), c.arg(6), FILE_OPEN, c.arg(8));
        c.ret(r)
    };
    0x00e4, xboxkrnl_00e4, "NtQueryDirectoryFile", |c| { let r = query_directory(c); c.ret(r) };
    0x00e7, xboxkrnl_00e7, "NtQueryFullAttributesFile", |c| { let r = query_full_attributes(c.arg(3), c.arg(4)); c.ret(r) };
    0x00e8, xboxkrnl_00e8, "NtQueryInformationFile", |c| { let r = query_information(c.arg(3), c.arg(4), c.arg(5), c.arg(6), c.arg(7)); c.ret(r) };
    0x00ef, xboxkrnl_00ef, "NtQueryVolumeInformationFile", |c| { let r = query_volume(c.arg(3), c.arg(4), c.arg(5), c.arg(6), c.arg(7)); c.ret(r) };
    0x00ff, xboxkrnl_00ff, "NtWriteFile", |c| { let r = write_file(c); c.ret(r) };
    0x00d8, xboxkrnl_00d8, "NtDeleteFile", |c| { let r = delete_file(c.arg(3)); c.ret(r) };
    0x00f0, xboxkrnl_00f0, "NtReadFile", |c| { let r = read_file(c); c.ret(r) };
    0x00f7, xboxkrnl_00f7, "NtSetInformationFile", |c| { let r = set_information(c.arg(3), c.arg(4), c.arg(5), c.arg(7)); c.ret(r) };
    0x0103, xboxkrnl_0103, "ObCreateSymbolicLink", |c| { let r = create_link(&ansi(c.arg(3)), &ansi(c.arg(4))); c.ret(r) };
    0x0104, xboxkrnl_0104, "ObDeleteSymbolicLink", |c| { let r = delete_link(&ansi(c.arg(3))); c.ret(r) };
    0x0111, xboxkrnl_0111, "ObReferenceObjectByName", |c| {
        // ObReferenceObjectByName(name*, attributes, type*, parse_context, object**): the device objects are not
        // modelled as guest objects, so no device resolves (xam's mount threads end on STATUS_NO_SUCH_DEVICE).
        let name = ansi(c.arg(3));
        static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut seen = SEEN.lock().unwrap();
        if !seen.contains(&name) {
            eprintln!("[fs] ObReferenceObjectByName({name:?}) -> no such device (further identical lookups are not logged)");
            seen.push(name);
        }
        c.ret(STATUS_NO_SUCH_DEVICE);
    };
    0x0113, xboxkrnl_0113, "ObTranslateSymbolicLink", |c| {
        // The kernel's own use: (link name*, translated name* with a caller buffer).
        let t = translate(&ansi(c.arg(3)));
        let out = c.arg(4);
        if out == 0 || mem::r16(out + 2) as usize <= t.len() {
            c.ret(0xC000_0023);
        } else {
            mem::write_bytes(mem::r32(out + 4), t.as_bytes());
            mem::w16(out, t.len() as u16);
            c.ret(0);
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_is_a_read_only_host_directory() {
        let dir = std::env::temp_dir().join(format!("wn-disc-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        std::fs::write(dir.join("Default.xex"), b"hello disc").unwrap();
        std::fs::write(dir.join("Sub").join("a.dat"), b"x").unwrap();
        assert!(matches!(resolve_path("\\Device\\Cdrom0\\default.xex"), Target::NoDevice));
        mount_disc(&dir).unwrap();
        for p in ["\\Device\\CdRom0\\default.xex", "\\Device\\cdrom0\\DEFAULT.XEX", "\\Device\\Cdrom0\\sub\\A.DAT"] {
            let Ok((None, Node::Host { dir: false, size }, _)) = locate(p) else { panic!("{p}") };
            assert!(size > 0);
        }
        assert!(matches!(locate("\\Device\\Cdrom0"), Ok((None, Node::Host { dir: true, .. }, _))));
        assert!(matches!(locate("\\Device\\Cdrom0\\nope.xex"), Err(STATUS_OBJECT_NAME_NOT_FOUND)));
        assert!(matches!(locate("\\Device\\Cdrom0\\..\\x"), Err(STATUS_OBJECT_NAME_NOT_FOUND)));
        let (root, rel) = (with(|fs| fs.disc.clone()).unwrap(), disc_rel("\\Device\\CdRom0\\Sub").unwrap());
        assert_eq!(disc_listing(&disc_find(&root, &rel).unwrap().0), vec![("a.dat".to_string(), false, 1)]);
        assert_eq!(disc_listing(&root).iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["Default.xex", "Sub"]);
        assert_eq!(host_file("\\Device\\CdRom0\\default.xex").unwrap().metadata().unwrap().len(), 10);
        with(|fs| fs.disc = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installer_files_are_not_flash_files() {
        assert!(installer_only("systemupdate.xex"));
        assert!(installer_only("SystemUpdate2pre.xex"));
        assert!(installer_only("oddupd1.xex"));
        assert!(!installer_only("dash.xex"));
        assert!(!installer_only("hud.xex"));
        assert!(matches!(resolve_path("\\Device\\DeviceAuth"), Target::Device));
    }

    #[test]
    fn links_and_devices() {
        assert_eq!(create_link("\\??\\Test:", "\\Device\\Harddisk0\\Partition2"), 0);
        assert_eq!(create_link("\\??\\test:", "\\x"), STATUS_OBJECT_NAME_COLLISION);
        assert_eq!(translate("\\??\\TEST:\\a\\b"), "\\Device\\Harddisk0\\Partition2\\a\\b");
        // titles also name the device without the `\??` directory
        assert_eq!(translate("\\test:\\a"), "\\Device\\Harddisk0\\Partition2\\a");
        assert_eq!(translate("TEST:\\a"), "\\Device\\Harddisk0\\Partition2\\a");
        assert!(matches!(resolve_path("\\??\\Test:\\a"), Target::NoDevice));
        assert!(matches!(resolve_path("\\Device\\Mu0\\x"), Target::NoDevice));
        assert!(matches!(resolve_path("\\Foo\\x"), Target::Missing));
        assert_eq!(delete_link("\\??\\Test:"), 0);
        assert_eq!(translate("\\SystemRoot\\dash.xex"), "\\Device\\Flash\\dash.xex");
        assert_eq!(translate("\\SystemRootX\\dash.xex"), "\\SystemRootX\\dash.xex");
    }
}

#[cfg(test)]
mod font_tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write;

    /// A patch font reduced to its first block: an sfnt directory with one `xttf` table.
    fn patch_font() -> Vec<u8> {
        let mut sfnt = vec![0u8; 12 + 16 + 8 + 256];
        sfnt[4..6].copy_from_slice(&1u16.to_be_bytes());
        sfnt[12..16].copy_from_slice(b"xttf");
        sfnt[20..24].copy_from_slice(&28u32.to_be_bytes());
        sfnt[24..28].copy_from_slice(&264u32.to_be_bytes());
        sfnt[28..32].copy_from_slice(&[0, 1, 0, 0]);
        for (i, b) in sfnt[36..].iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        let mut z = ZlibEncoder::new(Vec::new(), Compression::new(9));
        z.write_all(&sfnt).unwrap();
        let z = z.finish().unwrap();
        let mut f = vec![0u8; 0x2000];
        f[..4].copy_from_slice(b"xttf");
        f[0x10c..0x110].copy_from_slice(&0xee8u32.to_be_bytes());
        f[0x110..0x114].copy_from_slice(&(sfnt.len() as u32).to_be_bytes());
        f[0x118..0x118 + z.len()].copy_from_slice(&z);
        f
    }

    #[test]
    fn patch_font_gets_a_zero_xttf() {
        let mut f = patch_font();
        full_font_from_patch(&mut f).unwrap();
        let mut sfnt = vec![0u8; 12 + 16 + 8 + 256];
        let mut d = flate2::Decompress::new(true);
        d.decompress(&f[0x118..], &mut sfnt, flate2::FlushDecompress::Finish).unwrap();
        assert_eq!(&sfnt[28..36], &[0, 1, 0, 0, 0, 0, 0, 0]);
        assert!(sfnt[36..].iter().all(|&b| b == 0));
        assert!(full_font_from_patch(&mut [0u8; 64]).is_err());
    }

    #[test]
    fn hard_disk_is_a_writable_host_directory() {
        mem::init().unwrap();
        let dir = std::env::temp_dir().join(format!("wn-hdd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        mount_hdd(&dir).unwrap();
        let (h, iosb) = (mem::sys_alloc(8, 4), mem::sys_alloc(8, 4));
        let open = |rel: &str, disp: u32, opts: u32| open_hdd(h, iosb, &dir, rel, format!("{HDD_DEVICE}{rel}"), disp, opts);
        assert_eq!(open("\\Content", FILE_CREATE, FILE_DIRECTORY_FILE), STATUS_SUCCESS);
        assert_eq!(open("\\content", FILE_CREATE, FILE_DIRECTORY_FILE), STATUS_OBJECT_NAME_COLLISION);
        assert_eq!(open("\\Content\\Save.bin", FILE_OPEN, 0), STATUS_OBJECT_NAME_NOT_FOUND);
        assert_eq!(open("\\Nope\\Save.bin", FILE_OPEN_IF, 0), STATUS_OBJECT_PATH_NOT_FOUND);
        assert_eq!(open("\\Content\\Save.bin", FILE_OPEN_IF, 0), STATUS_SUCCESS);
        assert_eq!(mem::r32(iosb + 4), 2, "created");
        let file = host_file(&format!("{HDD_DEVICE}\\content\\SAVE.BIN")).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&*file, b"abc", 0).unwrap();
        assert_eq!(std::fs::read(dir.join("Content/Save.bin")).unwrap(), b"abc");
        assert_eq!(open("\\content\\save.bin", FILE_OPEN_IF, 0), STATUS_SUCCESS);
        assert_eq!(mem::r32(iosb + 4), 1, "opened");
        assert!(matches!(resolve_path(&format!("{HDD_DEVICE}\\Content")), Target::Hdd(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
