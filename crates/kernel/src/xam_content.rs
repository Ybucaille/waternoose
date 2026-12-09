//! The title's view of content storage, replacing the xam exports whose scenes never appear here.
//!
//! xam's own device selector is a scene (never shown) and its content calls go through its device-mount threads
//! (`\Device\BuiltInMuSfc`, `StfsCreateDevice`, absent here). The imports below are native instead: the one hard
//! disk of the console (`DEVICE_ID`, backed by the host directory behind `\Device\Harddisk0\Partition1`) is the
//! only device, so the selector answers by itself, as it does on a console with a single drive.

use crate::sync::{event_set, init_header, lock, new_handle, resolve, T_NOTIFICATION_EVENT};
use runtime::{mem, PPCContext};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

/// Device id of the hard disk in the title's calls.
pub const DEVICE_ID: u32 = 1;

const ERROR_SUCCESS: u32 = 0;
const ERROR_DEVICE_NOT_CONNECTED: u32 = 0x48F;
const ERROR_NO_MORE_FILES: u32 = 0x12;
const ERROR_IO_PENDING: u32 = 0x3E5;

/// True once the title asked for a device (the trace then shows every call).
pub fn selected() -> bool {
    SELECTED.load(std::sync::atomic::Ordering::Relaxed)
}

static SELECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn uptime() -> f64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
}

fn trace() -> bool {
    std::env::var_os("WN_XAMTRACE").is_some()
}

/// Completes a title's `XAM_OVERLAPPED` (`+0` result, `+4` length, `+0xC` event handle, `+0x10` routine,
/// `+0x14` its context, `+0x18` extended error) as a finished operation.
pub fn complete_overlapped(ov: u32, result: u32, length: u32, extended: u32) {
    if ov == 0 {
        return;
    }
    mem::w32(ov + 4, length);
    mem::w32(ov + 0x18, extended);
    mem::w32(ov, result);
    let ev = mem::r32(ov + 0xC);
    if ev != 0 {
        if let Some(o) = resolve(&lock(), ev) {
            event_set(o);
        }
    }
    if mem::r32(ov + 0x10) != 0 && trace() {
        eprintln!("[content] overlapped {ov:#x} has a completion routine {:#x} (not called)", mem::r32(ov + 0x10));
    }
}

/// `XamShowDeviceSelectorUI(user, content_type, flags, u32 total_requested, u32 *device_id, overlapped)`.
fn show_device_selector(c: &mut PPCContext) {
    let (device_ptr, ov) = (c.arg(7), c.arg(8));
    SELECTED.store(true, std::sync::atomic::Ordering::Relaxed);
    if std::env::var_os("WN_KTRACE_AFTER_SELECT").is_some() {
        crate::exports::set_tracing(true);
    }
    if trace() {
        eprintln!("[xam 0x2cb @{:.1}] XamShowDeviceSelectorUI(user {}, type {:#x}, flags {:#x}) -> device {DEVICE_ID} (overlapped {ov:#x}: event {:#x}, routine {:#x})", uptime(), c.arg(3), c.arg(4), c.arg(5), mem::r32(ov + 0xC), mem::r32(ov + 0x10));
    }
    if device_ptr != 0 {
        mem::w32(device_ptr, DEVICE_ID);
    }
    complete_overlapped(ov, ERROR_SUCCESS, 0, ERROR_SUCCESS);
    c.ret(ERROR_IO_PENDING);
}

/// `XamContentGetDeviceData(device_id, XDEVICE_DATA *out)`: `+0` id, `+4` type (1 = hard disk), `+8` and `+0x10`
/// total and free bytes, `+0x18` friendly name (27 UTF-16 characters). Synchronous.
fn get_device_data(c: &mut PPCContext) {
    let (dev, out) = (c.arg(3), c.arg(4));
    if trace() {
        eprintln!("[xam 0x25e] XamContentGetDeviceData({dev:#x}, {out:#x})");
    }
    if dev != DEVICE_ID || out == 0 {
        return c.ret(ERROR_DEVICE_NOT_CONNECTED);
    }
    mem::fill(out, 0, 0x4E);
    mem::w32(out, DEVICE_ID);
    mem::w32(out + 4, 1);
    mem::w64(out + 8, DEVICE_BYTES);
    mem::w64(out + 0x10, DEVICE_BYTES / 5 * 4);
    for (i, ch) in "Hard Drive".encode_utf16().enumerate() {
        mem::w16(out + 0x18 + 2 * i as u32, ch);
    }
    c.ret(ERROR_SUCCESS);
}

/// What the title is told about the disk: 20 GB, four fifths free (the files really go to the host).
const DEVICE_BYTES: u64 = 20 * 1024 * 1024 * 1024;

// ---- layout of the hard disk: `Content/<xuid>/<title id>/<content type>/<package name>/` ----

static TITLE_ID: AtomicU32 = AtomicU32::new(0);

/// Host API: the title being run (its package folders live under its id).
pub fn set_title_id(id: u32) {
    TITLE_ID.store(id, Ordering::Relaxed);
}

/// Size of an `XCONTENT_DATA` (`+0` device id, `+4` type, `+8` display name UTF-16, `+0x108` file name).
const XCONTENT_DATA: usize = 0x134;

/// The folder of the packages of `content_type` for `user` (index 0..3; anything else is shared content).
fn type_dir(user: u32, content_type: u32) -> Option<PathBuf> {
    let root = crate::fs::hdd_dir()?;
    let xuid = if user < 4 { crate::input::LOCAL_XUID } else { 0 };
    Some(root.join(format!("Content/{xuid:016X}/{:08X}/{content_type:08X}", TITLE_ID.load(Ordering::Relaxed))))
}

struct Enumerator {
    items: Vec<[u8; XCONTENT_DATA]>,
    next: usize,
}

static ENUMERATORS: Mutex<Option<HashMap<u32, Enumerator>>> = Mutex::new(None);

/// Called by NtClose for every object it releases.
pub fn closed(obj: u32) {
    if let Some(m) = ENUMERATORS.lock().unwrap().as_mut() {
        m.remove(&obj);
    }
}

/// The `XCONTENT_DATA` of the package `name` of a type folder (the display name saved with it, else the file name).
fn content_data(dir: &std::path::Path, content_type: u32, name: &str) -> [u8; XCONTENT_DATA] {
    let mut d = [0u8; XCONTENT_DATA];
    if let Ok(b) = std::fs::read(dir.join(format!("{name}.xdata"))) {
        if b.len() == XCONTENT_DATA {
            d.copy_from_slice(&b);
        }
    }
    if d[8..0x108].iter().all(|&b| b == 0) {
        for (i, ch) in name.encode_utf16().take(127).enumerate() {
            d[8 + 2 * i..10 + 2 * i].copy_from_slice(&ch.to_be_bytes());
        }
    }
    d[0..4].copy_from_slice(&DEVICE_ID.to_be_bytes());
    d[4..8].copy_from_slice(&content_type.to_be_bytes());
    d[0x108..0x108 + name.len().min(41)].copy_from_slice(&name.as_bytes()[..name.len().min(41)]);
    d
}

/// `XamContentCreateEnumerator(user, device, content_type, flags, items_per_enumerate, u32 *buffer_size, HANDLE *out)`.
fn create_enumerator(c: &mut PPCContext) {
    let (user, device, content_type, per, size_ptr, out) = (c.arg(3), c.arg(4), c.arg(5), c.arg(7), c.arg(8), c.arg(9));
    if trace() {
        eprintln!("[xam 0x25c] XamContentCreateEnumerator(user {user:#x}, device {device:#x}, type {content_type:#x}, flags {:#x}, items {per})", c.arg(6));
    }
    if device != DEVICE_ID && device != 0 {
        return c.ret(ERROR_DEVICE_NOT_CONNECTED);
    }
    let mut items = Vec::new();
    if let Some(dir) = type_dir(user, content_type) {
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        items = names.iter().map(|n| content_data(&dir, content_type, n)).collect();
    }
    if size_ptr != 0 {
        mem::w32(size_ptr, per * XCONTENT_DATA as u32);
    }
    let obj = mem::sys_alloc(0x20, 0x10);
    init_header(obj, T_NOTIFICATION_EVENT, 1);
    ENUMERATORS.lock().unwrap().get_or_insert_with(HashMap::new).insert(obj, Enumerator { items, next: 0 });
    let h = new_handle(&mut lock(), obj);
    if out != 0 {
        mem::w32(out, h);
    }
    c.ret(ERROR_SUCCESS);
}

/// `XamEnumerate(handle, flags, buffer, buffer_size, u32 *items_returned, overlapped)`.
fn enumerate(c: &mut PPCContext) {
    let (handle, buf, size, count_ptr, ov) = (c.arg(3), c.arg(5), c.arg(6), c.arg(7), c.arg(8));
    let Some(obj) = resolve(&lock(), handle) else { return c.ret(0x6) }; // ERROR_INVALID_HANDLE
    let mut g = ENUMERATORS.lock().unwrap();
    let Some(e) = g.as_mut().and_then(|m| m.get_mut(&obj)) else { return c.ret(0x6) };
    let room = size as usize / XCONTENT_DATA;
    let n = room.min(e.items.len() - e.next);
    for (i, it) in e.items[e.next..e.next + n].iter().enumerate() {
        mem::write_bytes(buf + (i * XCONTENT_DATA) as u32, it);
    }
    e.next += n;
    drop(g);
    let result = if n > 0 { ERROR_SUCCESS } else { ERROR_NO_MORE_FILES };
    if trace() {
        eprintln!("[xam 0x250] XamEnumerate({handle:#x}) -> {n} item(s), {result:#x}");
    }
    if ov != 0 {
        complete_overlapped(ov, result, n as u32, result);
        return c.ret(ERROR_IO_PENDING);
    }
    if count_ptr != 0 {
        mem::w32(count_ptr, n as u32);
    }
    c.ret(result);
}

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ALREADY_EXISTS: u32 = 0xB7;
const ERROR_BAD_ARGUMENTS: u32 = 0xA0;

/// C string of the guest at `p`, at most `max` bytes.
fn cstr(p: u32, max: usize) -> String {
    let b: Vec<u8> = mem::read_bytes(p, max).into_iter().take_while(|&b| b != 0).collect();
    String::from_utf8_lossy(&b).into_owned()
}

/// A name that cannot leave its folder.
fn plain_name(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains(['/', '\\', ':'])
}

/// `XamContentCreateEx(user, root_name, XCONTENT_DATA *, flags, u32 *disposition, u32 *license_mask, cache_size,
/// u64 content_size, overlapped)` (the ninth argument is on the stack, at `r1 + 0x54`). Creates or opens the package
/// folder of the content and mounts it as `<root_name>:`; the flags' low nibble is 1 create new, 2 create always,
/// 3 open existing, 4 open always, 5 truncate existing. Disposition: 1 created, 2 opened.
fn create_ex(c: &mut PPCContext) {
    let (user, root, data, flags, disp_ptr, lic_ptr) = (c.arg(3), c.arg(4), c.arg(5), c.arg(6), c.arg(7), c.arg(8));
    let ov = mem::r32(c.arg(1) + 0x54);
    let root_name = cstr(root, 32);
    let raw = mem::read_bytes(data, XCONTENT_DATA);
    let (content_type, name) = (u32::from_be_bytes(raw[4..8].try_into().unwrap()), cstr(data + 0x108, 42));
    let finish = |c: &mut PPCContext, r: u32| {
        if trace() {
            eprintln!("[content] CreateEx(user {user:#x}, root {root_name:?}, type {content_type:#x}, name {name:?}, flags {flags:#x}) -> {r:#x}");
        }
        if ov != 0 {
            complete_overlapped(ov, r, 0, r);
            c.ret(ERROR_IO_PENDING);
        } else {
            c.ret(r);
        }
    };
    let Some(dir) = type_dir(user, content_type) else { return finish(c, ERROR_DEVICE_NOT_CONNECTED) };
    if !plain_name(&name) || !plain_name(&root_name) {
        return finish(c, ERROR_BAD_ARGUMENTS);
    }
    let pkg = dir.join(&name);
    let exists = pkg.is_dir();
    let (r, created) = match flags & 0xF {
        1 if exists => (ERROR_ALREADY_EXISTS, false),
        3 | 5 if !exists => (ERROR_FILE_NOT_FOUND, false),
        1 | 2 | 4 => (ERROR_SUCCESS, !exists),
        _ => (ERROR_SUCCESS, false),
    };
    if r != ERROR_SUCCESS {
        return finish(c, r);
    }
    if (flags & 0xF == 2 || flags & 0xF == 5) && exists {
        let _ = std::fs::remove_dir_all(&pkg);
        let _ = std::fs::create_dir_all(&pkg);
    }
    if created || !pkg.is_dir() {
        if std::fs::create_dir_all(&pkg).is_err() {
            return finish(c, ERROR_BAD_ARGUMENTS);
        }
        let _ = std::fs::write(dir.join(format!("{name}.xdata")), &raw);
    }
    let rel = pkg.strip_prefix(crate::fs::hdd_dir().unwrap_or_default()).map(|p| p.to_string_lossy().replace('/', "\\")).unwrap_or_default();
    let link = format!("\\??\\{root_name}:");
    let _ = crate::fs::delete_link(&link);
    crate::fs::create_link(&link, &format!("{}\\{rel}", crate::fs::HDD_DEVICE));
    if disp_ptr != 0 {
        mem::w32(disp_ptr, if created || (flags & 0xF == 2 && !exists) { 1 } else { 2 });
    }
    if lic_ptr != 0 {
        mem::w32(lic_ptr, 0);
    }
    finish(c, ERROR_SUCCESS)
}

/// `XamContentClose(root_name, overlapped)` / `XamContentFlush(root_name, overlapped)`: the files are on the host
/// as soon as they are written, so both succeed and the `<root_name>:` link stays until the next create replaces it.
fn close_or_flush(c: &mut PPCContext) {
    let (root, ov) = (c.arg(3), c.arg(4));
    if trace() {
        eprintln!("[content] Close/Flush({:?})", cstr(root, 32));
    }
    if ov != 0 {
        complete_overlapped(ov, ERROR_SUCCESS, 0, ERROR_SUCCESS);
        return c.ret(ERROR_IO_PENDING);
    }
    c.ret(ERROR_SUCCESS)
}

/// The package folder and name an `XCONTENT_DATA` of the guest designates.
fn package_of(user: u32, data: u32) -> Option<(PathBuf, String, u32)> {
    let raw = mem::read_bytes(data, XCONTENT_DATA);
    let content_type = u32::from_be_bytes(raw[4..8].try_into().unwrap());
    let name = cstr(data + 0x108, 42);
    if !plain_name(&name) {
        return None;
    }
    Some((type_dir(user, content_type)?, name, content_type))
}

/// Finishes a call that takes an optional overlapped as its last argument.
fn finish_call(c: &mut PPCContext, ov: u32, r: u32) {
    if ov != 0 {
        complete_overlapped(ov, r, 0, r);
        c.ret(ERROR_IO_PENDING);
    } else {
        c.ret(r);
    }
}

/// `XamContentSetThumbnail(user, XCONTENT_DATA *, void *image, u32 size, overlapped)` (xam's own request fails here:
/// its content service never runs, and a title that sees the failure deletes the save and tries again for ever).
/// The image goes next to the package as `<name>.thumb`.
fn set_thumbnail(c: &mut PPCContext) {
    let (user, data, buf, size, ov) = (c.arg(3), c.arg(4), c.arg(5), c.arg(6), c.arg(7));
    let r = match package_of(user, data) {
        Some((dir, name, _)) if size <= 0x3D00 => {
            let _ = std::fs::write(dir.join(format!("{name}.thumb")), mem::read_bytes(buf, size as usize));
            ERROR_SUCCESS
        }
        _ => ERROR_BAD_ARGUMENTS,
    };
    if trace() {
        eprintln!("[content] SetThumbnail({size} bytes) -> {r:#x}");
    }
    finish_call(c, ov, r);
}

/// `XamContentDelete(user, XCONTENT_DATA *, overlapped)`: removes the package folder and its records.
fn delete(c: &mut PPCContext) {
    let (user, data, ov) = (c.arg(3), c.arg(4), c.arg(5));
    let r = match package_of(user, data) {
        Some((dir, name, _)) if dir.join(&name).is_dir() => {
            let _ = std::fs::remove_dir_all(dir.join(&name));
            let _ = std::fs::remove_file(dir.join(format!("{name}.xdata")));
            let _ = std::fs::remove_file(dir.join(format!("{name}.thumb")));
            ERROR_SUCCESS
        }
        Some(_) => ERROR_FILE_NOT_FOUND,
        None => ERROR_BAD_ARGUMENTS,
    };
    if trace() {
        eprintln!("[content] Delete -> {r:#x}");
    }
    finish_call(c, ov, r);
}

macro_rules! natives {
    ($($sym:ident $body:ident;)*) => {
        $( #[no_mangle] pub extern "C" fn $sym(cp: *mut PPCContext) {
            // SAFETY: recompiled code passes its live context.
            let c = unsafe { &mut *cp };
            $body(c)
        } )*
    };
}

natives! {
    xam_02cb show_device_selector;
    xam_025e get_device_data;
    xam_0259 create_ex;
    xam_025a close_or_flush;
    xam_0265 close_or_flush;
    xam_0260 set_thumbnail;
    xam_025b delete;
    xam_025c create_enumerator;
    xam_0250 enumerate;
}
