//! Loaded modules as the guest sees them: handles, resources (`XexGetModuleSection`) and exports.

use crate::sync::{STATUS_NOT_FOUND, STATUS_SUCCESS};

const STATUS_NO_SUCH_FILE: u32 = 0xC000_000F;
const STATUS_INVALID_IMAGE_FORMAT: u32 = 0xC000_007B;
use runtime::mem;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct ModuleInfo {
    pub name: String,
    /// Guest address of the module handle block.
    pub handle: u32,
    pub base: u32,
    /// Named resources: `(name, address, size)`.
    pub resources: Vec<(String, u32, u32)>,
    /// Exports: `(ordinal, address)`.
    pub exports: Vec<(u32, u32)>,
    /// Entry point and default stack size, when the module is an executable.
    pub entry: Option<(u32, u32)>,
    /// Set once `XexStartExecutable` has started it.
    pub started: bool,
    /// A DLL module: `XexLoadImage` runs its entry point as `DllMain(handle, 1, 0)`.
    pub dll: bool,
}

static MODULES: Mutex<Vec<ModuleInfo>> = Mutex::new(Vec::new());
/// Handle returned by the last `XexLoadExecutable`: the title `XexStartExecutable` starts.
static LOADED_EXECUTABLE: Mutex<u32> = Mutex::new(0);

/// Registers a module and returns its handle (a small guest block that holds the image base).
pub fn register(name: &str, base: u32, resources: Vec<(String, u32, u32)>, exports: Vec<(u32, u32)>) -> u32 {
    let handle = mem::sys_alloc(0x100, 0x10);
    mem::w32(handle + 0x58, base); // image base, where the loader keeps it
    MODULES.lock().unwrap().push(ModuleInfo { name: name.to_string(), handle, base, resources, exports, entry: None, started: false, dll: false });
    handle
}

/// Records the entry point and stack size of an executable module.
pub fn set_entry(handle: u32, entry: u32, stack: u32, dll: bool) {
    if let Some(m) = MODULES.lock().unwrap().iter_mut().find(|m| m.handle == handle) {
        m.entry = Some((entry, stack));
        m.dll = dll;
    }
}

/// Loads an auxiliary module (by bare name, e.g. `hud`) that is not loaded yet: the launcher builds or finds it in the
/// cache, maps it and registers it; `None` when it is not available.
pub type ImageLoader = Box<dyn Fn(&str) -> Option<u32> + Send + Sync>;

static IMAGE_LOADER: Mutex<Option<ImageLoader>> = Mutex::new(None);

pub fn set_image_loader(f: ImageLoader) {
    *IMAGE_LOADER.lock().unwrap() = Some(f);
}

fn module_stem(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").split('.').next().unwrap_or("").to_ascii_lowercase()
}

/// XexLoadImage(path, flags, version, handle*): a module already loaded is shared, an auxiliary one is loaded now.
fn load_image(c: &mut runtime::PPCContext) -> u32 {
    let path = mem::cstr(c.arg(3));
    let (out, stem) = (c.arg(6), module_stem(&path));
    let h = match handle_by_name(&path) {
        Some(h) => h,
        None if stem == "xboxkrnl" => kernel_handle(),
        None => {
            let loaded = IMAGE_LOADER.lock().unwrap().as_ref().and_then(|f| f(&stem));
            let Some(h) = loaded else {
                eprintln!("[kernel] XexLoadImage({path:?}): module {stem:?} is not in the cache and not in the update package");
                return STATUS_NO_SUCH_FILE;
            };
            let (entry, dll) = find(h).map(|m| (m.entry, m.dll)).unwrap_or((None, false));
            if let (Some((entry, _)), true) = (entry, dll) {
                let (lr, sp) = (c.lr, c.r[1]);
                let r = runtime::rt::guest_call_args(c, entry, &[h, 1, 0]);
                c.lr = lr;
                c.r[1] = sp;
                eprintln!("[kernel] XexLoadImage({path:?}): DllMain({h:#x}, 1, 0) at {entry:#010x} returned {r}");
            }
            h
        }
    };
    if out != 0 {
        mem::w32(out, h);
    }
    STATUS_SUCCESS
}

/// `(asked, loaded)`: when a title asks the loader for the module `asked`, `loaded` starts instead (the `game` role).
static LAUNCH_OVERRIDE: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Launcher-side override of xam's launch: xam starts the dashboard by itself with `XamLoaderLaunchTitle("", ..)`
/// (the console's reboot to dash), and nothing in the recompiled xam reads a disc in the tray. Until the disc
/// drive is modelled, the loader hands out the module `loaded` whenever `asked` is requested.
pub fn set_launch_override(asked: &str, loaded: &str) {
    *LAUNCH_OVERRIDE.lock().unwrap() = Some((asked.to_ascii_lowercase(), loaded.to_ascii_lowercase()));
}

/// XexLoadExecutable(path, handle*, ...): the module must already be in the cache (nothing is translated at run
/// time), so loading is a lookup; a module the launcher did not load fails with a message naming it.
pub fn load_executable(path: &str, out: u32) -> u32 {
    let redirected = LAUNCH_OVERRIDE.lock().unwrap().clone().filter(|(asked, _)| module_stem(path) == *asked);
    if let Some((asked, loaded)) = &redirected {
        eprintln!("[kernel] launch override: {path:?} asked for {asked}, loading {loaded} (the disc title) instead");
    }
    match handle_by_name(redirected.as_ref().map_or(path, |r| r.1.as_str())) {
        Some(h) => {
            if out != 0 {
                mem::w32(out, h);
            }
            *LOADED_EXECUTABLE.lock().unwrap() = h;
            eprintln!("[kernel] XexLoadExecutable({path:?}) -> module handle {h:#x}");
            STATUS_SUCCESS
        }
        None => {
            eprintln!("[kernel] XexLoadExecutable({path:?}): module not in the cache (not loaded by the launcher)");
            STATUS_NO_SUCH_FILE
        }
    }
}

/// XexStartExecutable(init_routine): the title process's first thread. As on the console, the thread runs xam's
/// `init_routine` (it creates the title heap and signals the launcher that the title is up) and then the entry
/// point of the executable `XexLoadExecutable` returned. xam and the title share one process here.
pub fn start_executable(init_routine: u32) -> u32 {
    let handle = *LOADED_EXECUTABLE.lock().unwrap();
    eprintln!("[kernel] XexStartExecutable(init routine {init_routine:#010x}): module handle {handle:#x}");
    let (name, entry, stack) = {
        let mut mods = MODULES.lock().unwrap();
        let Some(m) = mods.iter_mut().find(|m| m.handle == handle) else { return STATUS_NOT_FOUND };
        let Some((entry, stack)) = m.entry else { return STATUS_INVALID_IMAGE_FORMAT };
        if m.started {
            return STATUS_SUCCESS;
        }
        m.started = true;
        (m.name.clone(), entry, stack)
    };
    eprintln!("[kernel] XexStartExecutable: starting {name}'s title thread at {entry:#010x}");
    let b = runtime::thread::new_blocks(stack, entry);
    runtime::thread::spawn(&format!("title-{name}"), b, move |ctx| {
        crate::threads::set_process_type(1);
        if init_routine != 0 {
            runtime::rt::guest_call(ctx, init_routine);
            eprintln!("[kernel] title init routine {init_routine:#010x} returned {:#x}", ctx.r[3] as u32);
        }
        runtime::rt::guest_call(ctx, entry);
        eprintln!("[kernel] title {name} returned {:#x}", ctx.r[3] as u32);
    })
    .expect("spawn title thread");
    STATUS_SUCCESS
}

/// True once a title has been started with `XexStartExecutable`.
pub fn title_started() -> bool {
    MODULES.lock().unwrap().iter().any(|m| m.started)
}

/// `module+offset` for a guest address inside a loaded image (for logs), else the bare address.
pub fn describe_address(a: u32) -> String {
    let mods = MODULES.lock().unwrap();
    match mods.iter().filter(|m| m.base <= a).max_by_key(|m| m.base) {
        Some(m) if a - m.base < 0x0200_0000 => format!("{}+{:#x}", m.name, a - m.base),
        _ => format!("{a:#010x}"),
    }
}

/// Handle of a loaded module by file name (`xam.xex`, `dash.xex`, `xboxkrnl.exe`) or bare name; the
/// kernel itself has no recompiled image.
pub fn handle_by_name(name: &str) -> Option<u32> {
    let stem = name.rsplit(['\\', '/']).next()?.split('.').next()?.to_ascii_lowercase();
    MODULES.lock().unwrap().iter().find(|m| m.name.eq_ignore_ascii_case(&stem)).map(|m| m.handle)
}

fn find(handle: u32) -> Option<ModuleInfo> {
    MODULES.lock().unwrap().iter().find(|m| m.handle == handle).cloned()
}

/// XexGetModuleSection(handle, name, data*, size*).
pub fn get_section(handle: u32, name: &str, data_ptr: u32, size_ptr: u32) -> u32 {
    let Some(m) = find(handle) else { return STATUS_NOT_FOUND };
    match m.resources.iter().find(|r| r.0 == name) {
        Some(&(_, addr, size)) => {
            if std::env::var_os("WN_KTRACE").is_some() {
                eprintln!("[k] XexGetModuleSection({}, {name:?}) -> {addr:#x}+{size:#x}", m.name);
            }
            mem::w32(data_ptr, addr);
            mem::w32(size_ptr, size);
            STATUS_SUCCESS
        }
        None => {
            if std::env::var_os("WN_KTRACE").is_some() {
                eprintln!("[k] XexGetModuleSection({}, {name:?}) not found", m.name);
            }
            STATUS_NOT_FOUND
        }
    }
}

/// The named resource of any loaded module: `(address, size)`.
pub fn find_section(name: &str) -> Option<(u32, u32)> {
    let mods = MODULES.lock().unwrap();
    mods.iter().flat_map(|m| m.resources.iter()).find(|r| r.0 == name).map(|r| (r.1, r.2))
}

/// Guest handle of the kernel itself (`xboxkrnl.exe`), made on first use: its "image" is the native export table.
fn kernel_handle() -> u32 {
    if let Some(h) = handle_by_name("xboxkrnl") {
        return h;
    }
    register("xboxkrnl", 0x8001_0000, Vec::new(), Vec::new())
}

/// A guest code address standing for the native kernel export `ordinal` (`XexGetProcedureAddress` on the kernel).
fn kernel_procedure(ordinal: u32) -> Option<u32> {
    let e = crate::exports::all().into_iter().find(|e| e.ordinal == ordinal)?;
    let addr = 0x7D00_0000 + ordinal * 4;
    runtime::module::register_native(addr, e.func);
    Some(addr)
}

/// XexGetProcedureAddress(handle, ordinal, out*): exports of loaded modules and of the kernel.
pub fn get_procedure(handle: u32, ordinal: u32, out: u32) -> u32 {
    let Some(m) = find(handle) else { return STATUS_NOT_FOUND };
    if m.name == "xboxkrnl" {
        return match kernel_procedure(ordinal) {
            Some(a) => {
                mem::w32(out, a);
                STATUS_SUCCESS
            }
            None => STATUS_NOT_FOUND,
        };
    }
    match m.exports.iter().find(|e| e.0 == ordinal) {
        Some(&(_, addr)) => {
            mem::w32(out, addr);
            STATUS_SUCCESS
        }
        None => STATUS_NOT_FOUND,
    }
}

crate::exports! { EXPORTS;
    0x0196, xboxkrnl_0196, "XexGetModuleSection", |c| {
        let r = get_section(c.arg(3), &mem::cstr(c.arg(4)), c.arg(5), c.arg(6));
        c.ret(r);
    };
    0x0197, xboxkrnl_0197, "XexGetProcedureAddress", |c| {
        let r = get_procedure(c.arg(3), c.arg(4), c.arg(5));
        if r != 0 {
            eprintln!("[kernel] XexGetProcedureAddress(handle {:#x}, {:#x}) not found", c.arg(3), c.arg(4));
        }
        c.ret(r);
    };
    0x0198, xboxkrnl_0198, "XexLoadExecutable", |c| { let r = load_executable(&mem::cstr(c.arg(3)), c.arg(4)); c.ret(r) };
    0x0199, xboxkrnl_0199, "XexLoadImage", |c| { let r = load_image(c); c.ret(r) };
    0x01a0, xboxkrnl_01a0, "XexStartExecutable", |c| { let r = start_executable(c.arg(3)); c.ret(r) };
    0x01a1, xboxkrnl_01a1, "XexUnloadImage", |c| c.ret(STATUS_SUCCESS);
    0x01a3, xboxkrnl_01a3, "XexUnloadTitleModules", |c| c.ret(STATUS_SUCCESS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_sections_and_exports() {
        mem::init().unwrap();
        let h = register("t", 0x9800_0000, vec![("audio".into(), 0x9807_A000, 0x21958)], vec![(1, 0x9802_0E60)]);
        let (d, s) = (mem::sys_alloc(8, 8), mem::sys_alloc(8, 8));
        assert_eq!(get_section(h, "audio", d, s), 0);
        assert_eq!((mem::r32(d), mem::r32(s)), (0x9807_A000, 0x21958));
        assert_eq!(get_section(h, "nope", d, s), STATUS_NOT_FOUND);
        assert_eq!(get_section(h + 4, "audio", d, s), STATUS_NOT_FOUND);
        assert_eq!(get_procedure(h, 1, d), 0);
        assert_eq!(mem::r32(d), 0x9802_0E60);
        assert_eq!(mem::r32(h + 0x58), 0x9800_0000);
    }
}
