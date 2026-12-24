//! The Direct3D shim table (step 5.4 of `docs/bootanim.md`, section 4.2; per module since step 6.3). Same
//! mechanism as `probes`: `f_<addr>` definitions that come before the module's own in the lookup scope take
//! over every call. The addresses differ per module (`crates/sigs` finds them from the boot animation's
//! bodies), so the definitions are generated per module: a tiny shared object of trampolines
//! (`f_<addr>` -> `wn_d3d_dispatch(index, ctx)`) built into the module's cache directory and loaded
//! `RTLD_GLOBAL` before the module. Each entry is `Guest` (forward to the module's own body), `Wrap` (the
//! guest body runs, then a native hook) or `Native` (replaces the body). The `--trace-d3d` tracing of
//! step 5.2 runs around whatever runs; off by default.
//!
//! Output: per-entry call counts on stderr at exit, and a full log of the first frames (a frame is the
//! span between two calls of Swap, `0x980291F0`) in `cache/trace-d3d.log`. Pointer arguments are dumped
//! (first 56 bytes, guest endianness) in the log. Nothing of it belongs in the repository.

use runtime::{mem, PPCContext};
use gpu::native;
use sha1::Digest as _;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

pub static ENABLED: AtomicBool = AtomicBool::new(false);
static FRAME: AtomicU64 = AtomicU64::new(0);
static SEQ: AtomicU64 = AtomicU64::new(0);
static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);
static MAX_FRAMES: AtomicU64 = AtomicU64::new(3);
/// Extra frames to log in full (`--trace-frame N`).
static EXTRA: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// Device pointer (return value of CreateDevice), not dumped again and again.
static DEVICE: AtomicU64 = AtomicU64::new(0);
/// Entry points that return a new object.
const CREATORS: [&str; 8] = [
    "CreateVertexBuffer",
    "CreateTexture",
    "CreateRenderTarget",
    "CreateIndexBuffer",
    "CreateVertexDeclaration",
    "CreatePixelShader",
    "CreateVertexShader",
    "Direct3D_CreateDevice",
];

/// What an entry runs.
#[derive(Clone, Copy)]
enum Kind {
    Guest,
    Wrap(fn(&mut PPCContext, &[u64; 8])),
    Native(fn(&mut PPCContext)),
    /// Replaces the body when the hook returns true, runs the guest body otherwise.
    Either(fn(&mut PPCContext) -> bool),
}
use Kind::{Either, Guest, Native, Wrap};

/// What each entry point of `sigs::ENTRIES` runs (the same for every module: the table is by name).
/// Anything not listed is `Guest`: the setters, creators and getters keep their guest bodies, which only
/// maintain guest-memory state (`docs/bootanim.md` 4.1).
fn kind_of(name: &str) -> Kind {
    match name {
        "Direct3D_CreateDevice" => Wrap(native::create_device),
        "SetStreamSource" => Wrap(native::set_stream_source),
        "SetIndices" => Wrap(native::set_indices),
        "SetDepthStencilSurface" => Wrap(native::set_depth_stencil),
        "SetTexture" => Wrap(native::set_texture),
        "SetPixelShader" => Wrap(native::set_pixel_shader),
        "SetVertexShader" => Wrap(native::set_vertex_shader),
        "SetVertexDeclaration" => Wrap(native::set_vertex_declaration),
        "CreateVertexDeclaration" => Wrap(native::create_declaration),
        "CreatePixelShader" | "CreateVertexShader" => Wrap(native::create_shader),
        "SetRenderTarget_internal" => Wrap(native::set_render_target),
        "Device_SyncPresent" | "Device_FinishFrame" | "PersistDisplay" => Native(native::nothing),
        "Swap" => Native(native::swap),
        "Clear" => Native(native::clear),
        "ClearF" => Native(native::clear_f),
        "BeginTiling" => Native(native::begin_tiling),
        "EndTiling" => Native(native::end_tiling),
        "BeginVertices" => Native(native::begin_vertices),
        "EndVertices" => Native(native::end_vertices),
        "DrawVerticesUP" => Native(native::draw_vertices_up),
        "DrawVertices" => Native(native::draw_vertices),
        "DrawIndexedVertices" => Native(native::draw_indexed_vertices),
        "Resolve" => Native(native::resolve),
        // Far Cry 3 only (`CMD_BUFFER_ENTRIES`): command-buffer contexts record, `Run` replays.
        "BeginCommandBuffer" => Wrap(native::begin_command_buffer),
        "EndCommandBuffer" => Wrap(native::end_command_buffer),
        "RunCommandBuffers" => Wrap(native::run_command_buffers),
        "SubmitCommandBuffer" => Wrap(native::submit_command_buffer),
        "SubmitJob" => Either(native::wait_job_run),
        "BlockUntilFence" | "BlockUntilIdle" => Either(native::wait),
        "VertexBuffer_Lock" | "IndexBuffer_Lock" => Either(native::lock_buffer),
        _ => Guest,
    }
}

/// Entries sigs may fail to match without stopping the run. They are `Guest` (nothing native depends on
/// them), so a guest body that stays unshimmed only loses its line in the trace:
/// - `SetPixelShaderConstantF`: a setter writing `dev+0x1780`; guest code keeps it.
/// - `BaseTexture_GetTailBaseLevel`: a 2-instruction getter (ambiguous: hundreds of identical bodies).
/// - `BeginVertices`/`EndVertices`: XUI's text path (dash); xam's copy of `BeginVertices` does not match, and
///   xam draws nothing with them.
/// - `CreatePixelShader`/`CreateVertexShader`/`DrawVerticesUP`: inlined in the XDK 21173 build of Far Cry 3 (the
///   game calls the helpers they used to call); `docs/fc3.md`.
const OPTIONAL: [&str; 7] = [
    "SetPixelShaderConstantF",
    "BaseTexture_GetTailBaseLevel",
    "BeginVertices",
    "EndVertices",
    "CreatePixelShader",
    "CreateVertexShader",
    "DrawVerticesUP",
];

/// SHA-1 of the decompressed image of the one executable the addresses below belong to (Far Cry 3, EUR).
const FAR_CRY_3_IMAGE: &str = "81602bcc32d3ec3ee4108faa18bfbbd6c851416b";

fn is_far_cry_3(image: &[u8]) -> bool {
    crate::modbuild::hex(&sha1::Sha1::digest(image)) == FAR_CRY_3_IMAGE
}

/// The native side's structure layout for a build.
fn layout_of(build: sigs::Build) -> &'static gpu::layout::Layout {
    match build {
        sigs::Build::Xdk17559 => &gpu::d3d17559::LAYOUT,
        sigs::Build::Xdk2135 => &gpu::d3d2135::LAYOUT,
    }
}

/// The command-buffer entry points of Far Cry 3's Direct3D (XDK 21173; the boot animation,
/// dash and xam have no command buffers, so `sigs` does not know them): `BeginCommandBuffer(dev, cb, flags,
/// inherit, persist, tiles, tileCount)`, `EndCommandBuffer(dev)`, `RunCommandBuffers(parent, cbs, predication,
/// count, flags)` (appends buffers to a parent buffer) and `SubmitCommandBuffer(dev, parent, flags, ...)` (the main
/// device executes a parent; its one call site is `0x83325470`) and, from the game's own code, `SubmitJob(frame, index)`:
/// locks the job, submits its parent buffer, unlocks (the job's run takes the same lock). Each starts with `mflr r12`, which `setup` checks.
const CMD_BUFFER_ENTRIES: [(&str, u32); 5] = [("BeginCommandBuffer", 0x8366_BB40), ("EndCommandBuffer", 0x8366_CD68), ("RunCommandBuffers", 0x8366_CB78), ("SubmitCommandBuffer", 0x8366_C4C8), ("SubmitJob", 0x8333_3338)];

/// Which calls the trace counts and logs: the animation's code (`In`) or whatever is not D3D's own (`Outside`).
#[derive(Clone)]
pub enum Counted {
    In(std::ops::Range<u32>),
    Outside(std::ops::Range<u32>),
}

impl Counted {
    fn has(&self, lr: u32) -> bool {
        match self {
            Counted::In(r) => r.contains(&lr),
            Counted::Outside(r) => !r.contains(&lr),
        }
    }
}

struct Slot {
    name: String,
    addr: u32,
    kind: Kind,
    real: AtomicUsize,
    calls: AtomicU64,
    internal: AtomicU64,
}

struct Module {
    name: String,
    slots: Vec<Slot>,
    /// `dlopen` handle of the module, set once it is loaded.
    handle: AtomicUsize,
    counted: Counted,
    /// This module's `VdGlobalDevice` import slot (the native side reads the device through it), for title threads.
    device_slot: u32,
    /// Its `VdGlobalXamDevice` import slot, for system-process threads.
    xam_slot: u32,
    /// Where its D3D build keeps its state.
    layout: &'static gpu::layout::Layout,
}

const MAX_MODULES: usize = 4;
static MODULES: [OnceLock<Module>; MAX_MODULES] = [const { OnceLock::new() }; MAX_MODULES];

/// Sets the module's `dlopen` handle (after the module is loaded; the shims look their bodies up there).
pub fn set_handle(module: &str, handle: usize) {
    if let Some(m) = MODULES.iter().filter_map(OnceLock::get).find(|m| m.name == module) {
        m.handle.store(handle, Ordering::Relaxed);
    }
}

/// Builds and loads the shims of one module. `table` is the module's `sigs` table, `counted` the trace filter,
/// `extra` further `(name, address)` Guest entries that only exist to be traced. The shared object goes into
/// `dir`; call before the module itself is loaded.
pub fn install(module: &str, dir: &std::path::Path, table: &sigs::Table, counted: Counted, extra: &[(String, u32)], device_slot: u32, xam_slot: u32) -> Result<(), String> {
    let mut slots = Vec::new();
    for (name, _) in sigs::ENTRIES {
        match table.get(name) {
            Ok(addr) => slots.push(Slot { name: (*name).into(), addr, kind: kind_of(name), real: AtomicUsize::new(0), calls: AtomicU64::new(0), internal: AtomicU64::new(0) }),
            Err(e) if OPTIONAL.contains(name) || table.build.may_lack(name) => eprintln!("[run] d3d {module}: {name} not shimmed ({e}); guest code keeps it"),
            Err(e) => return Err(format!("d3d {module}: {e}")),
        }
    }
    for (name, addr) in extra {
        if !slots.iter().any(|s| s.addr == *addr) {
            slots.push(Slot { name: name.clone(), addr: *addr, kind: kind_of(name), real: AtomicUsize::new(0), calls: AtomicU64::new(0), internal: AtomicU64::new(0) });
        }
    }
    let index = MODULES.iter().position(|m| m.get().is_none()).ok_or("too many modules with D3D shims")?;
    let mut c = String::from("typedef struct PPCContext PPCContext;\nextern void wn_d3d_dispatch(unsigned idx, PPCContext *c);\n");
    for (i, s) in slots.iter().enumerate() {
        c.push_str(&format!("void f_{:08X}(PPCContext *c) {{ wn_d3d_dispatch({}u, c); }}\n", s.addr, (index << 16) | i));
    }
    let hash = crate::modbuild::hex(&sha1::Sha1::digest(c.as_bytes()))[..16].to_string();
    let so = dir.join(format!("d3dshim-{hash}.so"));
    if !so.exists() {
        let src = dir.join(format!("d3dshim-{hash}.c"));
        std::fs::write(&src, &c).map_err(|e| format!("{}: {e}", src.display()))?;
        let st = std::process::Command::new("clang")
            .args(["-O1", "-fPIC", "-shared", "-w", "-o"])
            .arg(&so)
            .arg(&src)
            .status()
            .map_err(|e| format!("clang: {e}"))?;
        if !st.success() {
            return Err("d3d shim build failed".into());
        }
    }
    let n = slots.len();
    let _ = MODULES[index].set(Module { name: module.into(), slots, handle: AtomicUsize::new(0), counted, device_slot, xam_slot, layout: layout_of(table.build) });
    let p = std::ffi::CString::new(so.to_str().unwrap()).unwrap();
    // SAFETY: loading the shared object we just built, before the module whose symbols it interposes.
    let lib = unsafe { libc::dlopen(p.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if lib.is_null() {
        // SAFETY: dlerror returns a valid string after a failure.
        let e = unsafe { std::ffi::CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
        return Err(format!("dlopen {}: {e}", so.display()));
    }
    eprintln!("[run] d3d {module}: {n} shims ({})", so.display());
    Ok(())
}

/// Entry of every shim: runs (and traces) the slot `idx` of a module.
///
/// # Safety
/// Called by the generated trampolines with the live context of the guest call.
#[no_mangle]
pub unsafe extern "C" fn wn_d3d_dispatch(idx: u32, c: *mut PPCContext) {
    let m = MODULES[(idx >> 16) as usize].get().expect("d3d module");
    let s = &m.slots[(idx & 0xFFFF) as usize];
    // A system-process thread (the boot animation) uses the Xam device, a title thread the global one.
    native::set_device_slot(if kernel::threads::process_type() == 2 { m.xam_slot } else { m.device_slot });
    gpu::layout::set(m.layout);
    if s.name == "Direct3D_CreateDevice" && m.name != "bootanim" {
        // dash opens its device once the boot animation, which owns the GPU first as on the console, has ended.
        kernel::ani::dash_ready(unsafe { &mut *c });
        native::set_device_slot(if kernel::threads::process_type() == 2 { m.xam_slot } else { m.device_slot });
        gpu::layout::set(m.layout);
    }
    if !ENABLED.load(Ordering::Relaxed) {
        unsafe { body(c, m, s) };
        return;
    }
    unsafe { traced(c, m, s) };
}

/// Runs the entry itself, without tracing.
unsafe fn body(c: *mut PPCContext, m: &Module, s: &Slot) {
    match s.kind {
        Guest if s.name.starts_with("w_") => unsafe {
            probe(s.addr, &*c, "in");
            real(m, s)(c);
            probe(s.addr, &*c, "out");
        },
        Guest => unsafe { real(m, s)(c) },
        Wrap(h) => {
            // The guest body clobbers r3..r10: the hook gets the arguments as they were at the call.
            let args: [u64; 8] = unsafe { std::array::from_fn(|i| (*c).r[3 + i]) };
            unsafe { real(m, s)(c) };
            h(unsafe { &mut *c }, &args);
        }
        Native(f) => f(unsafe { &mut *c }),
        Either(f) => {
            if !f(unsafe { &mut *c }) {
                unsafe { real(m, s)(c) }
            }
        }
    }
}

fn real(m: &Module, s: &Slot) -> unsafe extern "C" fn(*mut PPCContext) {
    let mut p = s.real.load(Ordering::Relaxed);
    if p == 0 {
        let n = std::ffi::CString::new(format!("f_{:08X}", s.addr)).unwrap();
        // SAFETY: handle returned by dlopen.
        p = unsafe { libc::dlsym(m.handle.load(Ordering::Relaxed) as *mut libc::c_void, n.as_ptr()) } as usize;
        assert!(p != 0, "trace target f_{:08X} not found in {}", s.addr, m.name);
        s.real.store(p, Ordering::Relaxed);
    }
    // SAFETY: the symbol is a recompiled function with the PPCFunc ABI.
    unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(*mut PPCContext)>(p) }
}

/// `WN_PROBE_FNS=addr,…` (diagnosis): logs r3..r6 on entry and exit of those guest functions to `WN_PROBE_LOG`.
fn probe(addr: u32, c: &PPCContext, when: &str) {
    static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
    let mut f = FILE.lock().unwrap();
    let file = f.get_or_insert_with(|| std::fs::File::create(std::env::var("WN_PROBE_LOG").unwrap_or_else(|_| "probe.txt".into())).expect("probe log"));
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    let _ = write!(file, "{}.{:06} ", ts.tv_sec, ts.tv_nsec / 1000);
    let w = |a: u64| safe_read(a as u32, 4).map_or(0xdead_dead, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let _ = match addr {
        // D3D chunk allocators: the new node is in dev+0x3664 (resources) or dev+0x3670 (fixups).
        0x8366B898 | 0x8366B940 if when == "out" => {
            let o = if addr == 0x8366B898 { 0x3664 } else { 0x3670 };
            writeln!(file, "t{} {addr:08X} out dev={:08x} cb={:08x} chunk={:08x}", unsafe { libc::gettid() }, c.r[3] as u32, w(c.r[3] + 0x3660), w(c.r[3] + o))
        }
        0x8366C350 if when == "in" => {
            let (n, arr) = (w(c.r[4] + 124), w(c.r[4] + 132));
            let cbs: Vec<String> = (0..n.min(8)).map(|i| w(u64::from(arr + 8 * i))).filter(|&cb| cb != 0).map(|cb| format!("cb={cb:08x}[70={:08x} 74={:08x} fence={:08x}]", w(u64::from(cb) + 0x70), w(u64::from(cb) + 0x74), w(u64::from(cb) + 8))).collect();
            writeln!(file, "t{} RUN fence={:08x} {}", unsafe { libc::gettid() }, w(c.r[4] + 8), cbs.join(" "))
        }
        _ => writeln!(file, "t{} {addr:08X} {when} r3={:08x} r4={:08x} r5={:08x} r6={:08x} r4*={:08x} lr={:08x}", unsafe { libc::gettid() }, c.r[3] as u32, c.r[4] as u32, c.r[5] as u32, c.r[6] as u32, w(c.r[4]), c.lr as u32),
    };
}

/// Reads guest memory without faulting.
fn safe_read(ea: u32, n: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    let local = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: n,
    };
    let remote = libc::iovec {
        iov_base: mem::ptr(ea).cast(),
        iov_len: n,
    };
    // SAFETY: process_vm_readv on our own process reports bad ranges as an error.
    let r = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
    (r == n as isize).then_some(buf)
}

fn dump(ea: u32) -> Option<String> {
    if !(0x1_0000..0x9FFF_FFF0).contains(&ea) && !(0xA000_0000..0xFFFF_FFF0).contains(&ea) {
        return None;
    }
    let b = safe_read(ea, 56)?;
    let mut s = String::new();
    for w in b.chunks(4) {
        let _ = write!(s, "{:08x} ", u32::from_be_bytes([w[0], w[1], w[2], w[3]]));
    }
    Some(s)
}

thread_local! { static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }

unsafe fn traced(c: *mut PPCContext, m: &Module, s: &Slot) {
    // SAFETY: caller passes a live context.
    if !m.counted.has(unsafe { (*c).lr } as u32) {
        s.internal.fetch_add(1, Ordering::Relaxed);
        unsafe { body(c, m, s) };
        return;
    }
    let (addr, name) = (s.addr, s.name.as_str());
    s.calls.fetch_add(1, Ordering::Relaxed);
    let frame = FRAME.load(Ordering::Relaxed);
    let logging =
        frame < MAX_FRAMES.load(Ordering::Relaxed) || EXTRA.lock().unwrap().contains(&frame);
    let depth = DEPTH.with(|d| d.replace(d.get() + 1));
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tid = unsafe { libc::gettid() };
    if logging {
        // SAFETY: caller passes a live context.
        let x = unsafe { &*c };
        let mut s = format!(
            "F{frame} #{seq} t{tid} {:w$}{addr:08X} {}",
            "",
            name,
            w = depth as usize * 2
        );
        let _ = write!(s, " lr={:08x}", x.lr as u32);
        for (i, v) in x.r.iter().enumerate().take(11).skip(3) {
            let _ = write!(s, " r{i}={:x}", *v as u32);
        }
        for (i, v) in x.f.iter().enumerate().take(5).skip(1) {
            if *v != 0.0 {
                let _ = write!(s, " f{i}={v}");
            }
        }
        for (i, v) in x.r.iter().enumerate().take(11).skip(3) {
            if *v == DEVICE.load(Ordering::Relaxed) {
                continue;
            }
            if let Some(d) = dump(*v as u32) {
                let _ = write!(s, "\n    [r{i}] {d}");
            }
        }
        emit(&s);
    }
    unsafe { body(c, m, s) };
    DEPTH.with(|d| d.set(depth));
    if name == "Direct3D_CreateDevice" {
        // SAFETY: as above.
        DEVICE.store(unsafe { (*c).r[3] }, Ordering::Relaxed);
    }
    if logging {
        let x = unsafe { &*c };
        let mut l = format!(
            "F{frame} #{seq} t{tid} {:w$}{addr:08X} ret r3={:x} f1={}",
            "",
            x.r[3] as u32,
            x.f[1],
            w = depth as usize * 2
        );
        // Creators return a resource header or a shader object: dump it.
        if CREATORS.contains(&name) {
            if let Some(d) = dump(x.r[3] as u32) {
                let _ = write!(l, "\n    [ret] {d}");
            }
        }
        emit(&l);
    }
    if name == "Swap" {
        FRAME.fetch_add(1, Ordering::Relaxed);
    }
}

fn emit(s: &str) {
    let mut g = LOG.lock().unwrap();
    if let Some(f) = g.as_mut() {
        let _ = writeln!(f, "{s}");
    }
}

/// Enables tracing; the log goes to `cache/trace-d3d.log`.
pub fn enable(frames: u64, extra: Vec<u64>) -> std::io::Result<()> {
    std::fs::create_dir_all("cache")?;
    *LOG.lock().unwrap() = Some(std::fs::File::create("cache/trace-d3d.log")?);
    MAX_FRAMES.store(frames, Ordering::Relaxed);
    *EXTRA.lock().unwrap() = extra;
    ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}

pub fn report() -> String {
    let mut s = format!("d3d trace: {} frames swapped; calls per entry point (counted callers / D3D itself):\n", FRAME.load(Ordering::Relaxed));
    for m in MODULES.iter().filter_map(OnceLock::get) {
        let _ = writeln!(s, " module {}", m.name);
        for e in &m.slots {
            let (a, b) = (e.calls.load(Ordering::Relaxed), e.internal.load(Ordering::Relaxed));
            if a + b > 0 || !e.name.starts_with("fn_") {
                let _ = writeln!(s, "  {:08X} {} {a} {b}", e.addr, e.name);
            }
        }
    }
    s
}

/// Finds the module's D3D entry points by signature (`reference` is the boot animation), generates and loads its
/// shims and tells the native side where the module keeps its device. Call before the module is `dlopen`ed;
/// `set_handle` after. With `trace` every function around D3D's entry points is shimmed too (named `fn_<addr>`),
/// to list what the module calls.
pub fn setup(img: &recomp::Image, reference: &recomp::Image, dir: &std::path::Path, trace: bool) -> Result<(), String> {
    // The command processor waits for the GPU thread before anything the guest can see.
    kernel::pm4::set_gate(kernel::pm4::Gate { sample: native::gpu_sample, wait: native::gpu_wait });
    let table = sigs::match_module(reference, img).map_err(|e| format!("d3d {}: {e}", img.module))?;
    eprintln!("[run] d3d {}: {} of {} entry points found by signature", img.module, table.unique_count(), table.found.len());
    let slot = table.device_global().map_err(|e| e.to_string())?;
    let xam_slot = table.xam_device_global.unwrap_or(slot);
    native::set_device_slot(slot);
    let far_cry_3 = is_far_cry_3(&img.data);
    if far_cry_3 {
        native::set_segment_state(0x5F60);
    }
    let addrs: Vec<u32> = table.found.iter().filter_map(|(n, _)| table.get(n).ok()).collect();
    let (lo, hi) = (*addrs.iter().min().unwrap(), *addrs.iter().max().unwrap());
    let (counted, extra) = if img.module == reference.module {
        (Counted::In(0x9800_E000..0x9802_0EF0), Vec::new())
    } else {
        let extra_probe: Vec<(String, u32)> = std::env::var("WN_PROBE_FNS").unwrap_or_default().split(',').filter_map(|a| u32::from_str_radix(a, 16).ok()).map(|a| (format!("w_{a:08X}"), a)).collect();
        let extra = if trace {
            recomp::analyse(img, &[]).functions.keys().filter(|&&a| a >= lo.saturating_sub(0x4000) && a < hi + 0x4000).map(|&a| (format!("fn_{a:08X}"), a)).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut extra = { let mut e = extra; e.extend(extra_probe); e };
        if far_cry_3 {
            for (name, addr) in CMD_BUFFER_ENTRIES {
                if img.word(addr) != Some(0x7D88_02A6) {
                    return Err(format!("d3d default: {name} is not at {addr:#x} (no `mflr r12` there)"));
                }
                extra.insert(0, (name.to_string(), addr));
            }
        }
        (Counted::Outside(lo..hi + 0x1000), extra)
    };
    install(&img.module, dir, &table, counted, &extra, slot, xam_slot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_build_chooses_the_layout() {
        assert_eq!(layout_of(sigs::Build::Xdk17559), &gpu::d3d17559::LAYOUT);
        assert_eq!(layout_of(sigs::Build::Xdk2135), &gpu::d3d2135::LAYOUT);
    }

    #[test]
    #[ignore = "needs dumps/fc3 and dumps/geometry-wars"]
    fn far_cry_3_addresses_apply_to_its_executable_only() {
        let image = |p: &str| recomp::Image::from_xex(&std::fs::read(crate::modbuild::repo_root().join("dumps").join(p)).unwrap()).unwrap();
        let fc3 = image("fc3/Far.Cry.3.EUR.X360-ZTM/default.xex");
        assert!(is_far_cry_3(&fc3.data), "{}", crate::modbuild::hex(&sha1::Sha1::digest(&fc3.data)));
        for (name, addr) in CMD_BUFFER_ENTRIES {
            assert_eq!(fc3.word(addr), Some(0x7D88_02A6), "{name}");
        }
        assert!(!is_far_cry_3(&image("geometry-wars/extracted/default.xex").data));
    }
}
