//! The `dash` role: recompiled `xam` and `dash` loaded together on the native kernel (`docs/dashboard.md` §2).
//! `xam.so` is loaded first (`RTLD_GLOBAL`), then `dash.so`; xam's `DllMain(handle, 1, 0)` runs on a guest thread.

use crate::{fail, modbuild, probes};
use runtime::{mem, module, rt, thread, PPCFuncEntry, PPCImportSlot};
use std::ffi::{c_void, CStr, CString};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use xex::xex2::Xex;


struct Loaded {
    name: String,
    handle: u32,
    entry: Option<u32>,
    stack: u32,
}

fn symbol_exists(name: &str) -> bool {
    let c = CString::new(name).unwrap();
    // SAFETY: lookup in the global scope of the process.
    !unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) }.is_null()
}

/// Builds (cached), maps and dlopens one module, fills its import slots and registers it with the kernel.
fn load(path: &str, name: &str, rebuild: bool) -> Result<Loaded, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let x = Xex::parse(&bytes).map_err(|e| format!("{path}: {e}"))?;
    let mut img = recomp::Image::from_xex(&bytes)?;
    img.module = name.to_string();
    let so = modbuild::ensure(&bytes, name, rebuild)?;
    let size = x.security.image_size.max(img.data.len() as u32);
    mem::map_image(img.base, size, &img.data);

    // SAFETY: loading the module we just built; its constructors are trivial.
    let lib = unsafe {
        let p = CString::new(so.to_str().unwrap()).unwrap();
        libc::dlopen(p.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL)
    };
    if lib.is_null() {
        // SAFETY: dlerror returns a valid string after a failure.
        let e = unsafe { CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
        return Err(format!("dlopen {}: {e}", so.display()));
    }
    let sym = |n: String| -> *const c_void {
        let c = CString::new(n).unwrap();
        // SAFETY: valid handle and symbol name.
        unsafe { libc::dlsym(lib, c.as_ptr()) }
    };
    let table = sym(format!("{name}_function_table")).cast::<PPCFuncEntry>();
    let slots = sym(format!("{name}_import_slots")).cast::<PPCImportSlot>();
    if table.is_null() || slots.is_null() {
        return Err(format!("{name}: module tables not found in the shared object"));
    }
    // SAFETY: tables emitted by the recompiler, zero-terminated.
    let n = unsafe { module::register_functions(img.base, img.base + size, table) };
    let (mut fns, mut vars, mut no_var) = (0, 0, Vec::new());
    // SAFETY: as above.
    unsafe {
        let mut p = slots;
        while (*p).slot != 0 {
            let s = &*p;
            let lib_name = CStr::from_ptr(s.library).to_string_lossy();
            if s.thunk != 0 {
                mem::w32(s.slot, s.thunk);
                fns += 1;
            } else {
                match kernel::variable_address(&lib_name, s.ordinal) {
                    Some(a) => mem::w32(s.slot, a),
                    None => no_var.push(format!("{lib_name}:{:#x}", s.ordinal)),
                }
                vars += 1;
            }
            p = p.add(1);
        }
    }
    if !no_var.is_empty() {
        return Err(format!("{name}: kernel variables not provided: {}", no_var.join(" ")));
    }
    // Imports that resolve to neither the kernel nor a loaded module would end in rt_import_missing.
    let mut missing = Vec::new();
    for i in img.imports.iter().filter(|i| i.thunk) {
        let stem = i.library.split('.').next().unwrap_or("");
        let ok = symbol_exists(&format!("{stem}_{:04x}", i.ordinal)) || symbol_exists(&format!("export_{stem}_{:04x}", i.ordinal));
        if !ok {
            let n = if stem == "xboxkrnl" { kernel::exports::name_of(i.ordinal) } else { None };
            missing.push(format!("{stem}:{:#x}{}", i.ordinal, n.map(|n| format!("({n})")).unwrap_or_default()));
        }
    }
    eprintln!("[run] {name}: {n} functions, import slots {fns} functions + {vars} variables, {} unresolved imports", missing.len());
    if !missing.is_empty() {
        eprintln!("[run] {name}: unresolved: {}", missing.join(" "));
    }
    let resources = x.resources.iter().map(|r| (r.name.clone(), r.address, r.size)).collect();
    let handle = kernel::modules::register(name, img.base, resources, img.exports.iter().map(|&(o, a)| (o, a)).collect());
    Ok(Loaded { name: name.to_string(), handle, entry: x.entry_point, stack: x.default_stack_size.unwrap_or(0x100000).max(0x100000) })
}

pub fn run(dash_path: &str, rebuild: bool, _headless: bool) -> i32 {
    if kernel::link_anchor() == 0 {
        return fail("no kernel exports");
    }
    let xam_path = std::env::var("WN_XAM").unwrap_or_else(|_| dash_path.replace("dash.xex", "xam.xex"));
    if let Err(e) = kernel::init() {
        return fail(&e);
    }
    let t_load = Instant::now();
    let xam = match load(&xam_path, "xam", rebuild) {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    let dash = match load(dash_path, "dash", rebuild) {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    eprintln!("[run] both modules loaded in {:.1?}", t_load.elapsed());
    if let Some(a) = kernel::variable_address("xboxkrnl.exe", kernel::vars::XEX_EXECUTABLE_MODULE_HANDLE) {
        mem::w32(a, dash.handle);
    }
    let Some(entry) = xam.entry else { return fail("xam has no entry point") };
    eprintln!("[run] calling {}'s DllMain({:#x}, 1, 0) at {entry:#010x} (title module {} = {:#x})", xam.name, xam.handle, dash.name, dash.handle);
    let blocks = thread::new_blocks(xam.stack, entry);
    let (tx, rx) = mpsc::channel();
    let t0 = Instant::now();
    let handle = xam.handle;
    thread::spawn("xam-dllmain", blocks, move |ctx| {
        ctx.r[3] = u64::from(handle);
        ctx.r[4] = 1;
        ctx.r[5] = 0;
        rt::guest_call(ctx, entry);
        let _ = tx.send(ctx.r[3] as u32);
    })
    .expect("spawn");
    let limit = std::env::var("WN_TIMEOUT").ok().and_then(|s| s.parse().ok()).unwrap_or(60u64);
    let code = match rx.recv_timeout(Duration::from_secs(limit)) {
        Ok(r3) => {
            eprintln!("[run] DllMain returned {r3} after {:.3} s", t0.elapsed().as_secs_f64());
            // Threads started by the subsystem inits keep running for a moment: a fault there is reported too.
            let grace = std::env::var("WN_GRACE_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(500u64);
            std::thread::sleep(Duration::from_millis(grace));
            i32::from(r3 != 1)
        }
        Err(_) => {
            eprintln!("[run] DllMain did not return within {limit} s");
            rt::dump_all_threads();
            1
        }
    };
    eprintln!("[run] {}", probes::report());
    eprint!("{}", kernel::summary());
    // SAFETY: ends the process without waiting for guest threads.
    unsafe { libc::_exit(code) }
}
