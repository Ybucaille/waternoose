//! Loaded modules as the guest sees them: handles, resources (`XexGetModuleSection`) and exports.

use crate::sync::{STATUS_NOT_FOUND, STATUS_SUCCESS};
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
}

static MODULES: Mutex<Vec<ModuleInfo>> = Mutex::new(Vec::new());

/// Registers a module and returns its handle (a small guest block that holds the image base).
pub fn register(name: &str, base: u32, resources: Vec<(String, u32, u32)>, exports: Vec<(u32, u32)>) -> u32 {
    let handle = mem::sys_alloc(0x100, 0x10);
    mem::w32(handle + 0x58, base); // image base, where the loader keeps it
    MODULES.lock().unwrap().push(ModuleInfo { name: name.to_string(), handle, base, resources, exports });
    handle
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
            mem::w32(data_ptr, addr);
            mem::w32(size_ptr, size);
            STATUS_SUCCESS
        }
        None => STATUS_NOT_FOUND,
    }
}

/// The named resource of any loaded module: `(address, size)`.
pub fn find_section(name: &str) -> Option<(u32, u32)> {
    let mods = MODULES.lock().unwrap();
    mods.iter().flat_map(|m| m.resources.iter()).find(|r| r.0 == name).map(|r| (r.1, r.2))
}

/// XexGetProcedureAddress(handle, ordinal, out*): exports of loaded modules only.
pub fn get_procedure(handle: u32, ordinal: u32, out: u32) -> u32 {
    let Some(m) = find(handle) else { return STATUS_NOT_FOUND };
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
    0x0199, xboxkrnl_0199, "XexLoadImage", |c| c.ret(0xC000_0135);
    0x01a1, xboxkrnl_01a1, "XexUnloadImage", |c| c.ret(0xC000_0135);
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
