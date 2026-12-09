//! The `dash` role: recompiled `xam` and `dash` loaded together on the native kernel (`docs/dashboard.md` §2).
//! `xam.so` is loaded first (`RTLD_GLOBAL`), then `dash.so`; xam's `DllMain(handle, 1, 0)` runs on a guest thread.

use crate::{d3d, fail, modbuild, probes, shaders, sound};
use runtime::{mem, module, rt, thread, PPCFuncEntry, PPCImportSlot};
use std::ffi::{c_void, CStr, CString};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use xex::xex2::Xex;


/// What the launcher passes to the dash role: the window, the frame dump and the D3D trace.
pub struct Options {
    pub headless: bool,
    pub window: Option<gpu::WindowHandles>,
    pub dump_dir: Option<std::path::PathBuf>,
    pub dump_at: Vec<u64>,
    pub trace_d3d: bool,
    pub extra_frames: Vec<u64>,
    /// `--no-bootanim`: dash alone, as before the chain existed (debugging).
    pub no_bootanim: bool,
    /// The `game` role: the title is `default.xex` of this disc directory (`\Device\CdRom0`), not the dashboard.
    pub disc: Option<std::path::PathBuf>,
}

struct Loaded {
    name: String,
    handle: u32,
    lib: usize,
    entry: Option<u32>,
    stack: u32,
}

fn symbol_exists(name: &str) -> bool {
    let c = CString::new(name).unwrap();
    // SAFETY: lookup in the global scope of the process.
    !unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) }.is_null()
}

/// Builds (cached), maps and dlopens one module, fills its import slots and registers it with the kernel.
fn load(path: &str, name: &str, rebuild: bool, d3d_reference: Option<&recomp::Image>, trace: bool) -> Result<Loaded, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let so = modbuild::ensure(&bytes, name, rebuild)?;
    if let Some(reference) = d3d_reference {
        // The title's D3D is replaced natively: the shims come before the module in the lookup scope.
        let mut img = recomp::Image::from_xex(&bytes)?;
        img.module = name.to_string();
        d3d::setup(&img, reference, so.parent().unwrap(), trace)?;
    }
    let m = load_bytes(&bytes, name, so)?;
    if d3d_reference.is_some() {
        d3d::set_handle(name, m.lib);
    }
    Ok(m)
}

/// Maps and dlopens one module whose shared object is `so`, fills its import slots and registers it.
fn load_bytes(bytes: &[u8], name: &str, so: std::path::PathBuf) -> Result<Loaded, String> {
    let path = name;
    let x = Xex::parse(bytes).map_err(|e| format!("{path}: {e}"))?;
    let mut img = recomp::Image::from_xex(bytes)?;
    img.module = name.to_string();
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
    if let Some(e) = x.entry_point {
        kernel::modules::set_entry(handle, e, x.default_stack_size.unwrap_or(0x100000).max(0x100000), x.module_flags & 0x8 != 0);
    }
    Ok(Loaded { name: name.to_string(), handle, lib: lib as usize, entry: x.entry_point, stack: x.default_stack_size.unwrap_or(0x100000).max(0x100000) })
}

/// Auxiliary modules of the update package (`$flash_<name>.xex`): built into the cache before the run (`WN_AUX`,
/// default `hud,ximecore`), loaded when the guest asks for them with `XexLoadImage`.
fn prepare_auxiliary(rebuild: bool) {
    let list = std::env::var("WN_AUX").unwrap_or_else(|_| "hud,ximecore".to_string());
    for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        match kernel::fs::flash_file(&format!("$flash_{name}.xex")) {
            Some(b) => {
                if let Err(e) = modbuild::ensure(&b, name, rebuild) {
                    eprintln!("[run] auxiliary module {name}: {e}");
                }
            }
            None => eprintln!("[run] auxiliary module {name}: not in the update package"),
        }
    }
    kernel::modules::set_image_loader(Box::new(|name| {
        let bytes = kernel::fs::flash_file(&format!("$flash_{name}.xex"))?;
        let Some(so) = modbuild::lookup(&bytes, name) else {
            eprintln!("[run] module {name} is in the update package but not in the cache: build it with WN_AUX={name}");
            return None;
        };
        match load_bytes(&bytes, name, so) {
            Ok(m) => Some(m.handle),
            Err(e) => {
                eprintln!("[run] cannot load {name}: {e}");
                None
            }
        }
    }));
}

/// xam finishes its start on its worker threads (it loads `hud`, registers devices...) after `DllMain` returns; the
/// console takes milliseconds for it and the recompiled run less, but the title must not start before it is over.
/// Waits until every guest thread other than the caller is at rest (blocked or sleeping) for 100 ms, 5 s at most.
fn settle() {
    let t0 = Instant::now();
    let calm = kernel::sync::wait_for_quiet(Duration::from_millis(100), Duration::from_secs(5));
    eprintln!("[run] xam settled: {} after {:.0?} ({} thread(s) at rest of {})", if calm { "yes" } else { "no" }, t0.elapsed(), kernel::sync::blocked_threads(), runtime::thread::thread_ids().len());
}

fn xam_export(m: &Loaded, ordinal: u32) -> Option<u32> {
    let out = mem::sys_alloc(4, 4);
    (kernel::modules::get_procedure(m.handle, ordinal, out) == 0).then(|| mem::r32(out))
}

/// Mounts the update package behind `\Device\Flash` (`WN_FLASH`, else the xeBuild 17559 package of `dumps/public`).
fn mount_flash() {
    let path = std::env::var("WN_FLASH").unwrap_or_else(|_| {
        modbuild::repo_root().join("dumps/public/jrunner-V3.4.0-r8/xeBuild__17559__su20076000_00000000").to_string_lossy().into_owned()
    });
    match std::fs::read(&path).map_err(|e| e.to_string()).and_then(kernel::fs::Flash::open) {
        Ok(f) => {
            kernel::fs::mount_flash(f);
            eprintln!("[run] \\Device\\Flash = {path} ({} entries)", kernel::fs::flash_files());
        }
        Err(e) => eprintln!("[run] update package {path}: {e}: \\Device\\Flash stays empty"),
    }
}

/// The console's kernel starts the boot animation on its own thread while xam starts: `Start(module, 0)` (export #1)
/// runs the whole animation. xam ends it through `AniTerminateAnimation` (export #2, see `kernel::ani`) and blocks
/// on it with `AniBlockOnAnimation` before it launches the dashboard.
fn start_bootanim(b: &Loaded, bytes: &[u8]) {
    let (Some(start), Some(ready)) = (xam_export(b, 1), xam_export(b, 2)) else {
        eprintln!("[run] bootanim: exports #1/#2 missing, no animation");
        return;
    };
    kernel::ani::activate(ready);
    // The animation reads static TLS (`tls_info`); the template is process-wide, and xam and dash, which use
    // `KeTlsAlloc`, ignore it.
    if let Some(t) = Xex::parse(bytes).ok().and_then(|x| x.tls_info) {
        thread::set_tls_template(thread::TlsTemplate { raw_address: t.raw_data_address, raw_size: t.raw_data_size, data_size: t.data_size, slot_count: t.slot_count });
    }
    let handle = b.handle;
    let blocks = thread::new_blocks(b.stack.max(0x100000), start);
    thread::spawn("bootanim", blocks, move |ctx| {
        kernel::threads::set_process_type(2);
        ctx.r[3] = u64::from(handle);
        ctx.r[4] = 0;
        rt::guest_call(ctx, start);
        eprintln!("[run] bootanim: Start returned");
        kernel::ani::finished();
    })
    .expect("spawn bootanim");
}

/// Where the update package's modules (`$flash_xam.xex`, `$flash_bootanim.xex`) are extracted, for the `game` role.
fn flash_module(file: &str) -> String {
    modbuild::repo_root().join("dumps/extracted/17559").join(file).to_string_lossy().into_owned()
}

pub fn run(dash_path: &str, rebuild: bool, mut opt: Options) -> i32 {
    if kernel::link_anchor() == 0 {
        return fail("no kernel exports");
    }
    let game = opt.disc.is_some();
    // The role names the title module: its `.so` and the module registered with the kernel.
    let title_name = if game { "default" } else { "dash" };
    if game {
        opt.no_bootanim = true;
    }
    let xam_path = std::env::var("WN_XAM").unwrap_or_else(|_| if game { flash_module("$flash_xam.xex") } else { dash_path.replace("dash.xex", "xam.xex") });
    if let Err(e) = kernel::init() {
        return fail(&e);
    }
    mount_flash();
    if let Some(d) = &opt.disc {
        if let Err(e) = kernel::fs::mount_disc(d) {
            return fail(&e);
        }
        eprintln!("[run] \\Device\\CdRom0 = {}", d.display());
        // The hard disk exists for the game role only (the dashboard keeps booting as on a console without one).
        let hdd = hdd_dir();
        if let Err(e) = kernel::fs::mount_hdd(&hdd) {
            return fail(&e);
        }
        eprintln!("[run] \\Device\\Harddisk0\\Partition1 = {}", hdd.display());
        if let Some(t) = std::fs::read(dash_path).ok().and_then(|b| Xex::parse(&b).ok().and_then(|x| x.execution_info.map(|e| e.title_id))) {
            kernel::xam_content::set_title_id(t);
        }
    }
    // The boot animation is the reference build of D3D (`crates/sigs`); the title's shaders go to the cache.
    let reference_path = std::env::var("WN_BOOTANIM").unwrap_or_else(|_| if game { flash_module("$flash_bootanim.xex") } else { dash_path.replace("dash.xex", "bootanim.xex") });
    let reference_bytes = match std::fs::read(&reference_path) {
        Ok(b) => b,
        Err(e) => return fail(&format!("{reference_path}: {e}")),
    };
    let reference = match recomp::Image::from_xex(&reference_bytes) {
        Ok(mut i) => {
            i.module = "bootanim".into();
            i
        }
        Err(e) => return fail(&e),
    };
    let dash_bytes = match std::fs::read(dash_path) {
        Ok(b) => b,
        Err(e) => return fail(&format!("{dash_path}: {e}")),
    };
    let shader_dir = modbuild::cache_dir(&dash_bytes).join("shaders");
    match recomp::Image::from_xex(&dash_bytes) {
        Ok(img) => {
            if let Err(e) = shaders::ensure(&img, &shader_dir, rebuild) {
                return fail(&e);
            }
        }
        Err(e) => return fail(&e),
    }
    // The boot animation runs in the same process (as on the console, where the kernel starts it while xam starts):
    // its shaders join dash's in the GPU's table (keyed by guest container address, so they do not collide).
    let mut more_shader_dirs = Vec::new();
    if !opt.no_bootanim {
        let dir = modbuild::cache_dir(&reference_bytes).join("shaders");
        if let Err(e) = shaders::ensure(&reference, &dir, rebuild) {
            return fail(&e);
        }
        more_shader_dirs.push(dir);
        sound::configure(false);
    }
    gpu::configure(gpu::Config { headless: opt.headless, window: opt.window, dump_dir: opt.dump_dir, dump_at: opt.dump_at, shader_dir: Some(shader_dir), more_shader_dirs });
    if opt.trace_d3d {
        if let Err(e) = d3d::enable(3, opt.extra_frames.clone()) {
            return fail(&format!("cannot open cache/trace-d3d.log: {e}"));
        }
    }
    let t_load = Instant::now();
    let bootanim = if opt.no_bootanim {
        None
    } else {
        match load(&reference_path, "bootanim", rebuild, Some(&reference), opt.trace_d3d) {
            Ok(m) => {
                probes::MODULE.store(m.lib, std::sync::atomic::Ordering::Relaxed);
                Some(m)
            }
            Err(e) => return fail(&e),
        }
    };
    let xam = match load(&xam_path, "xam", rebuild, None, false) {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    let dash = match load(dash_path, title_name, rebuild, Some(&reference), opt.trace_d3d) {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    eprintln!("[run] both modules loaded in {:.1?}", t_load.elapsed());
    if let Some(a) = kernel::variable_address("xboxkrnl.exe", kernel::vars::XEX_EXECUTABLE_MODULE_HANDLE) {
        mem::w32(a, dash.handle);
    }
    let Some(entry) = xam.entry else { return fail("xam has no entry point") };
    eprintln!("[run] calling {}'s DllMain({:#x}, 1, 0) at {entry:#010x} (title module {} = {:#x})", xam.name, xam.handle, dash.name, dash.handle);
    prepare_auxiliary(rebuild);
    if game {
        eprintln!("[run] game role: xam's own launch of the dashboard is overridden by the disc title (kernel launch override)");
        kernel::modules::set_launch_override("dash", title_name);
        kernel::input::enable_local_user();
    }
    if let Some(b) = &bootanim {
        start_bootanim(b, &reference_bytes);
    }
    let blocks = thread::new_blocks(xam.stack, entry);
    let (tx, rx) = mpsc::channel();
    let t0 = Instant::now();
    let handle = xam.handle;
    let Some(launch) = xam_export(&xam, 0x1A4) else { return fail("xam does not export XamLoaderLaunchTitle (0x1A4)") };
    thread::spawn("xam-dllmain", blocks, move |ctx| {
        kernel::threads::set_process_type(2); // xam is part of the system process
        ctx.r[3] = u64::from(handle);
        ctx.r[4] = 1;
        ctx.r[5] = 0;
        rt::guest_call(ctx, entry);
        let r3 = ctx.r[3] as u32;
        for a in std::env::var("WN_PEEK").unwrap_or_default().split(',').filter_map(|a| u32::from_str_radix(a.trim_start_matches("0x"), 16).ok()) {
            eprintln!("[run] peek {a:#010x} = {:#010x}", mem::r32(a));
        }
        let _ = tx.send(r3);
        if r3 == 1 && std::env::var_os("WN_NOLAUNCH").is_none() {
            settle();
            // As the console does: XAM launches the dashboard (`XamLoaderLaunchTitle`, ordinal 0x1A4).
            let path = mem::sys_alloc(0x40, 4);
            let title = if game { "\\Device\\Cdrom0\\default.xex" } else { "\\SystemRoot\\dash.xex" };
            mem::write_bytes(path, format!("{title}\0").as_bytes());
            if kernel::modules::title_started() {
                eprintln!("[run] xam already started the dashboard by itself: no second XamLoaderLaunchTitle");
            } else {
                let r = rt::guest_call_args(ctx, launch, &[path, 0]);
                eprintln!("[run] XamLoaderLaunchTitle returned {r:#x}");
            }
        }
    })
    .expect("spawn");
    let limit = std::env::var("WN_TIMEOUT").ok().and_then(|s| s.parse().ok()).unwrap_or(60u64);
    let code = match rx.recv_timeout(Duration::from_secs(limit)) {
        Ok(r3) => {
            eprintln!("[run] DllMain returned {r3} after {:.3} s", t0.elapsed().as_secs_f64());
            // Threads started by the subsystem inits keep running for a moment: a fault there is reported too.
            let grace = std::env::var("WN_GRACE_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(500u64);
            std::thread::sleep(Duration::from_millis(grace));
            eprint!("{}", kernel::sync::wait_report());
            if std::env::var_os("WN_DUMP").is_some() {
                rt::dump_all_threads();
            }
            i32::from(r3 != 1)
        }
        Err(_) => {
            eprintln!("[run] DllMain did not return within {limit} s");
            rt::dump_all_threads();
            1
        }
    };
    eprintln!("[run] {}", probes::report());
    if opt.trace_d3d {
        eprint!("{}", d3d::report());
    }
    eprint!("{}", kernel::summary());
    // SAFETY: ends the process without waiting for guest threads.
    unsafe { libc::_exit(code) }
}

/// Host directory behind the hard disk: `$WN_HDD_PATH`, else `$XDG_DATA_HOME/waternoose/hdd` (`~/.local/share/...`).
fn hdd_dir() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("WN_HDD_PATH") {
        return p.into();
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".local/share")))
        .unwrap_or_else(|| ".".into());
    base.join("waternoose/hdd")
}
