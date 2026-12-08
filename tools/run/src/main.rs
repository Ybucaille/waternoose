//! `run <module.xex> [bootanim] [--rebuild] [--trace-d3d [--trace-frame N]...] [--headless] [--no-bootanim] [--mute]
//! [--dump-frames <dir> --dump-at <n,...>]`: recompiles the module (cached), loads it and plays
//! the XAM role by calling export #1 `Start(module handle, 0)` on a guest thread. Unless `--headless`,
//! the launcher's main thread owns a window and its event loop, and the module runs on another thread.

mod input;
mod sound;
mod d3d;
mod dash;
mod modbuild;
mod probes;
mod shaders;

use runtime::{mem, module, rt, thread, PPCFuncEntry, PPCImportSlot};
use std::ffi::{c_void, CStr, CString};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use xex::xex2::Xex;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

fn usage() -> i32 {
    eprintln!("usage: run <module.xex> [bootanim] [--rebuild] [--trace-d3d [--trace-frame N]...] [--headless] [--mute] [--fixed-dt] [--dump-frames <dir> --dump-at <n,...>]");
    2
}

fn fail(msg: &str) -> i32 {
    eprintln!("run: {msg}");
    1
}

struct Args {
    path: String,
    role: String,
    rebuild: bool,
    trace_d3d: bool,
    extra_frames: Vec<u64>,
    headless: bool,
    dump_dir: Option<std::path::PathBuf>,
    dump_at: Vec<u64>,
    no_bootanim: bool,
}

/// The window lives on the main thread; the module runs on a thread started once the window exists.
struct App {
    start: Option<Box<dyn FnOnce(Option<gpu::WindowHandles>) + Send>>,
    window: Option<Window>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("waternoose")
            .with_inner_size(LogicalSize::new(1280, 720));
        let w = el.create_window(attrs).expect("window");
        let handles = gpu::WindowHandles {
            display: w.display_handle().expect("display handle").as_raw(),
            window: w.window_handle().expect("window handle").as_raw(),
        };
        self.window = Some(w);
        input::start();
        if let Some(f) = self.start.take() {
            std::thread::Builder::new()
                .name("run".into())
                .spawn(move || f(Some(handles)))
                .expect("run thread");
        }
    }

    fn window_event(&mut self, _el: &ActiveEventLoop, _id: WindowId, ev: WindowEvent) {
        if matches!(ev, WindowEvent::CloseRequested) {
            // SAFETY: ends the process, guest threads included.
            unsafe { libc::_exit(0) }
        }
        if let WindowEvent::KeyboardInput { event, .. } = &ev {
            if let winit::keyboard::PhysicalKey::Code(k) = event.physical_key {
                input::key_event(k, event.state.is_pressed());
            }
        }
    }
}

fn main() -> std::process::ExitCode {
    let mut path = None;
    let mut role = String::from("bootanim");
    let mut rebuild = false;
    let mut trace_d3d = false;
    let mut extra_frames = Vec::new();
    let mut headless = false;
    let mut no_bootanim = false;
    let mut dump_dir = None;
    let mut dump_at = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--rebuild" => rebuild = true,
            "--trace-d3d" => trace_d3d = true,
            "--trace-frame" => match args.next().and_then(|v| v.parse().ok()) {
                Some(n) => extra_frames.push(n),
                None => return std::process::ExitCode::from(usage() as u8),
            },
            "--headless" => headless = true,
            "--no-bootanim" => no_bootanim = true,
            // SAFETY: single-threaded argument parsing, before the module threads start.
            // SAFETY: as above.
            "--mute" => unsafe { std::env::set_var("WN_MUTE", "1") },
            "--fixed-dt" => unsafe { std::env::set_var("WN_FIXED_DT", "1") },
            "--dump-frames" => match args.next() {
                Some(d) => dump_dir = Some(std::path::PathBuf::from(d)),
                None => return std::process::ExitCode::from(usage() as u8),
            },
            "--dump-at" => match args.next().map(|v| v.split(',').map(|n| n.trim().parse()).collect::<Result<Vec<u64>, _>>()) {
                Some(Ok(v)) => dump_at = v,
                _ => return std::process::ExitCode::from(usage() as u8),
            },
            s if path.is_none() => path = Some(s.to_string()),
            s => role = s.to_string(),
        }
    }
    let Some(path) = path else { return std::process::ExitCode::from(usage() as u8) };
    let a = Args { path, role, rebuild, trace_d3d, extra_frames, headless, dump_dir, dump_at, no_bootanim };
    if a.headless && input::has_script() {
        input::start();
    }
    if a.headless {
        return std::process::ExitCode::from(run_module(a, None) as u8);
    }
    let start: Box<dyn FnOnce(Option<gpu::WindowHandles>) + Send> = Box::new(move |h| {
        let code = run_module(a, h);
        // SAFETY: failure path of the module thread: end the process.
        unsafe { libc::_exit(code) }
    });
    let el = match EventLoop::new() {
        Ok(e) => e,
        Err(e) => return std::process::ExitCode::from(fail(&format!("no window system ({e}); try --headless")) as u8),
    };
    el.set_control_flow(ControlFlow::Wait);
    let mut app = App { start: Some(start), window: None };
    if let Err(e) = el.run_app(&mut app) {
        return std::process::ExitCode::from(fail(&format!("event loop: {e}")) as u8);
    }
    std::process::ExitCode::SUCCESS
}

fn run_module(a: Args, window: Option<gpu::WindowHandles>) -> i32 {
    let Args { path, role, rebuild, trace_d3d, extra_frames, headless, dump_dir, dump_at, no_bootanim } = a;
    if role == "dash" || role == "game" {
        let disc = (role == "game").then(|| std::path::Path::new(&path).parent().map(|p| if p.as_os_str().is_empty() { std::path::PathBuf::from(".") } else { p.to_path_buf() }).unwrap());
        return dash::run(&path, rebuild, dash::Options { headless, window, dump_dir, dump_at, trace_d3d, extra_frames, no_bootanim, disc });
    }
    if role != "bootanim" {
        return fail("the roles are `bootanim`, `dash` and `game`");
    }
    // Keep the kernel exports linked into the executable.
    if kernel::link_anchor() == 0 {
        return fail("no kernel exports");
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return fail(&format!("{path}: {e}")),
    };
    let x = match Xex::parse(&bytes) {
        Ok(x) => x,
        Err(e) => return fail(&format!("{path}: {e}")),
    };
    let img = match recomp::Image::from_xex(&bytes) {
        Ok(i) => i,
        Err(e) => return fail(&e),
    };
    let module_name = img.module.clone();
    let shader_dir = modbuild::cache_dir(&bytes).join("shaders");
    if let Err(e) = shaders::ensure(&img, &shader_dir, rebuild) {
        return fail(&e);
    }
    sound::configure(false);
    gpu::configure(gpu::Config { headless, window, dump_dir, dump_at, shader_dir: Some(shader_dir), more_shader_dirs: Vec::new() });
    let so = match modbuild::ensure(&bytes, &module_name, rebuild) {
        Ok(p) => p,
        Err(e) => return fail(&e),
    };

    if let Err(e) = kernel::init() {
        return fail(&e);
    }
    let size = x.security.image_size.max(img.data.len() as u32);
    mem::map_image(img.base, size, &img.data);
    if let Some(t) = x.tls_info {
        thread::set_tls_template(thread::TlsTemplate {
            raw_address: t.raw_data_address,
            raw_size: t.raw_data_size,
            data_size: t.data_size,
            slot_count: t.slot_count,
        });
    }

    if let Err(e) = d3d::setup(&img, &img, so.parent().unwrap(), trace_d3d) {
        return fail(&e);
    }
    // SAFETY: loading the module we just built; its constructors are trivial.
    let lib = unsafe {
        let p = CString::new(so.to_str().unwrap()).unwrap();
        libc::dlopen(p.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL)
    };
    if lib.is_null() {
        // SAFETY: dlerror returns a valid string after a failure.
        let e = unsafe { CStr::from_ptr(libc::dlerror()) }
            .to_string_lossy()
            .into_owned();
        return fail(&format!("dlopen {}: {e}", so.display()));
    }
    d3d::set_handle(&module_name, lib as usize);
    probes::MODULE.store(lib as usize, Ordering::Relaxed);
    if trace_d3d {
        if let Err(e) = d3d::enable(3, extra_frames.clone()) {
            return fail(&format!("cannot open cache/trace-d3d.log: {e}"));
        }
    }
    let sym = |name: String| -> *const c_void {
        let c = CString::new(name).unwrap();
        // SAFETY: valid handle and symbol name.
        unsafe { libc::dlsym(lib, c.as_ptr()) }
    };
    let table = sym(format!("{module_name}_function_table")).cast::<PPCFuncEntry>();
    let slots = sym(format!("{module_name}_import_slots")).cast::<PPCImportSlot>();
    if table.is_null() || slots.is_null() {
        return fail("module tables not found in the shared object");
    }
    // SAFETY: tables emitted by the recompiler, zero-terminated.
    let n = unsafe { module::register_functions(img.base, img.base + size, table) };
    eprintln!("[run] {n} functions registered");
    let (mut fns, mut vars) = (0, 0);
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
                    None => {
                        return fail(&format!(
                            "kernel variable {lib_name} ordinal {:#x} is not provided",
                            s.ordinal
                        ))
                    }
                }
                vars += 1;
            }
            p = p.add(1);
        }
    }
    eprintln!("[run] import slots: {fns} functions, {vars} variables");

    let resources = x
        .resources
        .iter()
        .map(|r| (r.name.clone(), r.address, r.size))
        .collect();
    let handle = kernel::modules::register(
        &module_name,
        img.base,
        resources,
        img.exports.iter().map(|&(o, a)| (o, a)).collect(),
    );
    let Some(&(_, start)) = img.exports.iter().find(|e| e.0 == 1) else {
        return fail("module has no export #1");
    };
    eprintln!("[run] calling export #1 Start({handle:#x}, 0) at {start:#010x}");

    let blocks = thread::new_blocks(
        x.default_stack_size.unwrap_or(0x100000).max(0x100000),
        start,
    );
    let (tx, rx) = mpsc::channel();
    let t0 = Instant::now();
    thread::spawn("xam-start", blocks, move |ctx| {
        ctx.r[3] = u64::from(handle);
        ctx.r[4] = 0;
        rt::guest_call(ctx, start);
        let _ = tx.send(ctx.r[3] as u32);
    })
    .expect("spawn");
    // XAM role, second half: once the dashboard is ready XAM calls export #2 with 0, which lets the
    // animation end at the end of its timeline (a non-zero argument stops it immediately).
    if let Some(&(_, ready)) = img.exports.iter().find(|e| e.0 == 2) {
        let after_ms = std::env::var("WN_READY_AFTER_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(500u64);
        let b = thread::new_blocks(0x10000, ready);
        thread::spawn("xam-ready", b, move |ctx| {
            std::thread::sleep(Duration::from_millis(after_ms));
            eprintln!("[run] XAM: dashboard ready, calling export #2(0) at {ready:#010x}");
            ctx.r[3] = 0;
            rt::guest_call(ctx, ready);
        })
        .expect("spawn");
    }
    let limit = std::env::var("WN_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120u64);
    let code = match rx.recv_timeout(Duration::from_secs(limit)) {
        Ok(r3) => {
            eprintln!(
                "[run] Start returned r3={r3:#x} after {:.3} s of wall time",
                t0.elapsed().as_secs_f64()
            );
            0
        }
        Err(_) => {
            eprintln!("[run] Start did not return within {limit} s");
            rt::dump_all_threads();
            1
        }
    };
    eprintln!("[run] {}", probes::report());
    if trace_d3d {
        eprint!("{}", d3d::report());
    }
    eprint!("{}", kernel::summary());
    eprintln!("{}", gpu::native::report());
    // SAFETY: ends the process without waiting for guest threads.
    unsafe { libc::_exit(code) }
}
