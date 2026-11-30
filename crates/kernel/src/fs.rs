//! Device tree, symbolic links and the `Nt*File` family (`docs/dashboard.md` section 2, "Files").
//!
//! `\Device\Flash` (and `\SystemRoot`, a link to it) is the content of the update package, read-only and read straight
//! from its PIRS container; `\Device\CdRom0`, `\Device\Mu*`, `\Device\Mass*` and `\Device\Harddisk0` are absent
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
        let d = Arc::new(self.pkg.extract(&self.entries[i]).map_err(|e| e.to_string())?);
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

#[derive(Clone, Copy)]
enum Node {
    Dir(Option<usize>),
    File(usize),
    /// A kernel device with no storage behind it (`\Device\DeviceAuth`): it opens, its controls fail.
    Device,
}

/// Where a path ends up once links are translated.
enum Target {
    Flash(String),
    Device,
    NoDevice,
    Missing,
}

#[derive(Default)]
struct Fs {
    flash: Option<Arc<Flash>>,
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

/// Applies the link table to a path until no link matches.
pub fn translate(path: &str) -> String {
    let mut p = path.to_string();
    with(|fs| {
        for _ in 0..8 {
            let Some((name, target)) = fs.links.iter().find(|(n, _)| same_prefix(&p, n)) else { break };
            p = format!("{target}{}", &p[name.len()..]);
        }
    });
    p
}

fn resolve_path(path: &str) -> Target {
    let p = translate(path);
    if same_prefix(&p, "\\Device\\Flash") {
        return Target::Flash(p["\\Device\\Flash".len()..].to_string());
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
        (Node::Dir(_), _) => (ATTR_DIRECTORY | ATTR_READONLY, 0),
        (Node::File(i), Some(f)) => (ATTR_NORMAL | ATTR_READONLY, u64::from(f.entries[i].size)),
        _ => (ATTR_NORMAL, 0),
    }
}

/// NtCreateFile / NtOpenFile.
fn open_file(handle_ptr: u32, oa: u32, iosb: u32, disposition: u32, options: u32) -> u32 {
    let path = object_path(oa);
    let st = match locate(&path) {
        Err(e) => e,
        Ok((_, n, full)) => match n {
            _ if disposition != FILE_OPEN && disposition != FILE_OPEN_IF => STATUS_MEDIA_WRITE_PROTECTED,
            Node::File(_) if options & FILE_DIRECTORY_FILE != 0 => STATUS_NOT_A_DIRECTORY,
            Node::Dir(_) if options & FILE_NON_DIRECTORY_FILE != 0 => STATUS_FILE_IS_A_DIRECTORY,
            _ => {
                let obj = mem::sys_alloc(0x20, 0x10);
                sync::init_header(obj, sync::T_NOTIFICATION_EVENT, 1);
                with(|fs| fs.open.insert(obj, OpenFile { path: full, node: n, pos: 0, cursor: 0 }));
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

/// Called by NtClose before the handle is dropped.
pub fn closed(obj: u32) {
    with(|fs| fs.open.remove(&obj));
}

fn file_of(handle: u32) -> Option<u32> {
    let o = resolve(&lock(), handle)?;
    with(|fs| fs.open.contains_key(&o)).then_some(o)
}

/// NtReadFile(handle, event, apc, apc_ctx, iosb, buffer, length, byte_offset*).
fn read_file(c: &runtime::PPCContext) -> u32 {
    let (handle, event, iosb, buf, len, off_ptr) = (c.arg(3), c.arg(4), c.arg(7), c.arg(8), c.arg(9) as u64, c.arg(10));
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_HANDLE };
    let Some(flash) = with(|fs| fs.flash.clone()) else { return STATUS_NO_SUCH_DEVICE };
    let (node, pos) = with(|fs| {
        let f = &fs.open[&obj];
        (f.node, if off_ptr != 0 { mem::r64(off_ptr) } else { f.pos })
    });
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
    let Some(flash) = with(|fs| fs.flash.clone()) else { return STATUS_NO_SUCH_DEVICE };
    let (node, pos) = with(|fs| {
        let f = &fs.open[&obj];
        (f.node, f.pos)
    });
    let (attrs, size) = node_attrs(Some(&flash), node);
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

/// NtSetInformationFile(handle, iosb, info, length, class): only the file position.
fn set_information(handle: u32, iosb: u32, info: u32, class: u32) -> u32 {
    let Some(obj) = file_of(handle) else { return STATUS_INVALID_HANDLE };
    if class == 14 {
        let p = mem::r64(info);
        with(|fs| fs.open.get_mut(&obj).unwrap().pos = p);
        set_iosb(iosb, STATUS_SUCCESS, 0);
        return STATUS_SUCCESS;
    }
    STATUS_MEDIA_WRITE_PROTECTED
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
fn query_volume(iosb: u32, info: u32, length: u32, class: u32) -> u32 {
    let flash_size = with(|fs| fs.flash.as_ref().map_or(0, |f| f.entries.iter().map(|e| u64::from(e.size)).sum::<u64>()));
    match class {
        3 if length >= 0x18 => {
            mem::w64(info, flash_size.div_ceil(0x1000));
            mem::w64(info + 8, 0);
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
    let Some(flash) = with(|fs| fs.flash.clone()) else { return STATUS_NO_SUCH_DEVICE };
    let Node::Dir(dir) = with(|fs| fs.open[&obj].node) else { return STATUS_NOT_A_DIRECTORY };
    if class != 1 && class != 12 {
        return STATUS_INVALID_INFO_CLASS;
    }
    let kids = flash.children(dir);
    let want = (filter != 0).then(|| ansi(filter)).filter(|s| !s.is_empty() && s != "*");
    let mut cur = with(|fs| {
        let f = fs.open.get_mut(&obj).unwrap();
        if restart & 0xff != 0 {
            f.cursor = 0;
        }
        f.cursor
    });
    while cur < kids.len() {
        let e = &flash.entries[kids[cur]];
        let shown = e.name.get(FLASH_PREFIX.len()..).filter(|_| dir.is_none()).unwrap_or(&e.name).to_string();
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
            let attrs = if e.is_directory { ATTR_DIRECTORY | ATTR_READONLY } else { ATTR_NORMAL | ATTR_READONLY };
            let size = if e.is_directory { 0 } else { u64::from(e.size) };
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

crate::exports! { EXPORTS;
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
    0x00ef, xboxkrnl_00ef, "NtQueryVolumeInformationFile", |c| { let r = query_volume(c.arg(4), c.arg(5), c.arg(6), c.arg(7)); c.ret(r) };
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
        assert_eq!(create_link("\\??\\Test:", "\\Device\\Harddisk0\\Partition1"), 0);
        assert_eq!(create_link("\\??\\test:", "\\x"), STATUS_OBJECT_NAME_COLLISION);
        assert_eq!(translate("\\??\\TEST:\\a\\b"), "\\Device\\Harddisk0\\Partition1\\a\\b");
        assert!(matches!(resolve_path("\\??\\Test:\\a"), Target::NoDevice));
        assert!(matches!(resolve_path("\\Device\\Mu0\\x"), Target::NoDevice));
        assert!(matches!(resolve_path("\\Foo\\x"), Target::Missing));
        assert_eq!(delete_link("\\??\\Test:"), 0);
        assert_eq!(translate("\\SystemRoot\\dash.xex"), "\\Device\\Flash\\dash.xex");
        assert_eq!(translate("\\SystemRootX\\dash.xex"), "\\SystemRootX\\dash.xex");
    }
}
