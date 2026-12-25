//! The native entry points: what replaces the guest bodies of D3D's GPU-facing functions. All take
//! the live context of the guest call.

use crate::bind::State;
use crate::cmdbuf::{Buffer, Recorder};
use crate::d3d17559 as t;
use crate::layout::{self, StreamOffset};
use crate::decode::{self, Shadows};
use crate::draw::{self, Source};
use crate::exec::Queue;
use crate::latch;
use crate::vk::Gpu;
use runtime::{mem, PPCContext};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);
/// Bindings recorded by the wrapped setters. Lock order: `STATE` before `GPU`. While the GPU thread's queue is in
/// use ([`queued`]), `STATE` and `GPU` are its own: no guest call takes them.
static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Command buffers: what context devices record between Begin and End, and the texture bindings of those devices
/// (`crate::cmdbuf`). Lock order: `DRAW`, `RECORDER` (never held across a draw), `STATE`, `GPU`.
static RECORDER: std::sync::LazyLock<Mutex<Recorder<Op>>> = std::sync::LazyLock::new(|| Mutex::new(Recorder::default()));
/// Notified when a `RunCommandBuffers` gives a parent its children (a waiting `SubmitCommandBuffer`).
static RUN_ARRIVED: Condvar = Condvar::new();
static CB_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
/// Serialises, on the synchronous path, the sequences that set the shared bindings and then draw (a draw of the
/// main device and the replay of a command buffer from another thread must not interleave). The GPU thread is alone
/// on the queued path and does not take it.
static DRAW: Mutex<()> = Mutex::new(());
/// The sixteen texture bindings of the main device: all the guest side keeps that a snapshot does not hold.
static TEXTURES: Mutex<[u32; 16]> = Mutex::new([0; 16]);
/// Counters of the command-buffer path (`WN_CB_LOG=1` also logs each Begin, End and Run).
static CB_BEGUN: AtomicU64 = AtomicU64::new(0);
static CB_RUNS: AtomicU64 = AtomicU64::new(0);
static CB_SUBMITS: AtomicU64 = AtomicU64::new(0);
static CB_RECORDED: AtomicU64 = AtomicU64::new(0);
static CB_REPLAYED: AtomicU64 = AtomicU64::new(0);
/// `WN_CB_STAT=1`: counters printed every 50 frames (see `cb_stat`).
static CB_ENDED: AtomicU64 = AtomicU64::new(0);
static CB_ENDED_OPS: AtomicU64 = AtomicU64::new(0);
static CB_RUN_MISSING: AtomicU64 = AtomicU64::new(0);
static CB_WAIT_LATE: AtomicU64 = AtomicU64::new(0);
static CB_DIRECT: AtomicU64 = AtomicU64::new(0);
static CB_EMPTY_BY_LR: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
static CB_STAT_LAST: Mutex<[u64; 12]> = Mutex::new([0; 12]);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static FENCE_UPDATES: AtomicU64 = AtomicU64::new(0);
static WPTR_SEEN: AtomicU32 = AtomicU32::new(0);
static WPTR_REPORTED: AtomicBool = AtomicBool::new(false);
/// `CP_RB_WPTR` when the device was created: once the guest moves it, the ring is live.
static WPTR_AT_CREATE: AtomicU32 = AtomicU32::new(0);
/// Latched by [`ring_live`]: the write pointer may come round to its first value again.
static LIVE: AtomicBool = AtomicBool::new(false);
/// `dev + offset` of a 64-bit word D3D keeps its in-flight command segments in (high word: one bit per segment
/// in flight, low word: counter); 0 when the build has none known. Set per module by [`set_segment_state`].
static SEGMENT_STATE: AtomicU32 = AtomicU32::new(0);

/// Tells the native side where this module's D3D keeps its in-flight segment mask (Far Cry 3's build: `dev + 0x5F60`).
pub fn set_segment_state(offset: u32) {
    SEGMENT_STATE.store(offset, Ordering::Relaxed);
}

// Per guest thread: the boot animation (a system-process thread) keeps its device in `VdGlobalXamDevice`, dash
// in `VdGlobalDevice`, and both run in one process.
thread_local! {
    static DEVICE_SLOT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Sets the device cell the calling thread's D3D uses (`0x98000438` or `0x9800043C` in the boot animation,
/// `0x92000F3C` or `0x92000F38` in dash).
pub fn set_device_slot(slot: u32) {
    DEVICE_SLOT.set(slot);
}

/// The guest device structure (0 until `CreateDevice` has run).
pub fn device() -> u32 {
    match DEVICE_SLOT.get() {
        0 => 0,
        slot => match mem::r32(slot) {
            0 => 0,
            var => mem::r32(var),
        },
    }
}

/// Wrap hook of `Direct3D_CreateDevice`: the guest built the device struct, create the native device.
///
/// Device type 2 is a command-buffer context (Far Cry 3 creates eight beside the main device): it is only
/// registered, it has no ring of its own to watch.
pub fn create_device(_c: &mut PPCContext, args: &[u64; 8]) {
    if u(args[1]) == 2 {
        let dev = mem::r32(u(args[5]));
        if dev != 0 {
            RECORDER.lock().unwrap().register_context(dev);
            if cb_log() {
                eprintln!("[cb] context device {dev:#x} created on {}", thread_name());
            }
        }
        return;
    }
    let mut g = GPU.lock().unwrap();
    if g.is_none() {
        match Gpu::new(crate::config()) {
            Ok(x) => {
                if logging() {
                    eprintln!("[gpu] {} shaders loaded", x.shader_count());
                    log_defaults();
                }
                *g = Some(x)
            }
            Err(e) => {
                eprintln!("[gpu] cannot create the Vulkan device: {e}");
                std::process::exit(1);
            }
        }
    }
    let wptr = mem::r32(t::CP_RB_WPTR);
    WPTR_SEEN.store(wptr, Ordering::Relaxed);
    WPTR_AT_CREATE.store(wptr, Ordering::Relaxed);
    LIVE.store(false, Ordering::SeqCst);
}

/// Whether guest code feeds the ring: it has moved `CP_RB_WPTR` since the device was created. The kernel's
/// command processor (`gpu-cp`) then executes the fence writes and `INTERRUPT`s D3D put in the ring, in order.
pub fn ring_live() -> bool {
    if LIVE.load(Ordering::SeqCst) {
        return true;
    }
    let moved = mem::r32(t::CP_RB_WPTR) != WPTR_AT_CREATE.load(Ordering::Relaxed);
    if moved {
        LIVE.store(true, Ordering::SeqCst);
    }
    moved
}

/// D3D's fence bookkeeping for what the native side replaces.
///
/// Fences: D3D writes each fence into its ring (`EVENT_WRITE_SHD` to the mailbox, word 0 the fence, word 1
/// the ring position), after the commands it covers and the `INTERRUPT`s of the callbacks inserted before it.
/// Once the ring is live ([`ring_live`]) the command processor executes those writes in order, so a fence
/// passes only after the callbacks before it have run: the mailbox is left to it. Publishing the next fence
/// here instead raced ahead of the callbacks (Far Cry 3 reused a command buffer whose completion callback had
/// not run yet, and the late callback freed the blocks the buffer had just been given). Before the ring is
/// live (the boot animation, which never feeds it), nothing would ever write the mailbox, so the next fence
/// number goes into it and the read pointer is D3D's own write cursor.
///
/// The same goes for D3D's in-flight segment mask: with a live ring the guest's frame jobs retire the segments
/// (started by a ring callback) and the command processor waits for them (`WAIT_REG_MEM`), so the mask is theirs.
/// Only the in-flight count, which no packet writes, is cleared either way.
pub fn complete_fences() {
    let dev = device();
    if dev == 0 {
        return;
    }
    let l = layout::current();
    if mem::r32(dev + l.in_flight) != 0 {
        mem::w32(dev + l.in_flight, 0);
    }
    if ring_live() {
        return;
    }
    // Command segments in flight: the guest retires them itself (from a frame job) once the GPU is done, but
    // nothing is ever in flight here, and a full mask (32 segments) makes `BlockOnResources` spin forever.
    let seg = SEGMENT_STATE.load(Ordering::Relaxed);
    if seg != 0 && mem::r32(dev + seg) != 0 {
        mem::w32(dev + seg, 0);
    }
    let mailbox = mem::r32(dev + l.fence_mailbox);
    if mailbox == 0 {
        return;
    }
    // Word 1 of the mailbox is the ring read-pointer write-back (the block D3D gave to
    // `VdEnableRingBufferRPtrWriteBack`): a ring address with the lap count in bits 0-1, the format
    // `BeginCommandSpace` compares its targets against. (`CP_RB_WPTR` is only the last kicked position.)
    let cursor = mem::r32(dev + l.ring_cursor);
    if cursor != 0 {
        mem::w32(mailbox + 4, (cursor & !3) | (mem::r32(dev + l.ring_lap) & 3));
    }
    let next = mem::r32(dev + l.next_fence);
    if (next.wrapping_sub(mem::r32(mailbox)) as i32) > 0 {
        mem::w32(mailbox, next);
        FENCE_UPDATES.fetch_add(1, Ordering::Relaxed);
    }
}

/// Completes a native call: returns 0 and keeps D3D's fence bookkeeping coherent.
pub fn noop(c: &mut PPCContext) {
    c.r[3] = 0;
    complete_fences();
}

/// `BlockUntilFence` / `BlockUntilIdle`: native work is complete when a native call returns, but once the ring
/// is live the fence is the command processor's to pass: returns false to let the guest body kick the ring and
/// wait for it.
pub fn wait(c: &mut PPCContext) -> bool {
    if ring_live() {
        return false;
    }
    c.r[3] = 0;
    complete_fences();
    true
}

/// `Device_SyncPresent`, `Device_FinishFrame`, `PersistDisplay`: nothing to present yet.
pub fn nothing(c: &mut PPCContext) {
    noop(c);
}

pub(crate) fn fps_enabled() -> bool {
    fps_on()
}

fn fps_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WN_FPS_LOG").is_some())
}

/// Time spent in the device per call kind over the current `WN_FPS_LOG` window: (calls, seconds).
static TIMES: std::sync::Mutex<std::collections::BTreeMap<String, (u32, f64)>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// `WN_FPS_LOG=1`: prints the presentation rate over each 2 s window.
fn fps_log(frame: u64) {
    static WINDOW: std::sync::Mutex<Option<(std::time::Instant, u64)>> = std::sync::Mutex::new(None);
    if !fps_on() {
        return;
    }
    let mut w = WINDOW.lock().unwrap();
    let (start, first) = *w.get_or_insert((std::time::Instant::now(), frame));
    let secs = start.elapsed().as_secs_f64();
    if secs >= 2.0 {
        eprintln!("[fps] frame {frame}: {:.1} images/s (swap on {})", (frame - first) as f64 / secs, std::thread::current().name().unwrap_or("?"));
        let mut m = TIMES.lock().unwrap();
        let line: Vec<String> = m.iter().map(|(k, (n, t))| format!("{k} {n}x {t:.2}s")).collect();
        let (fl, fw, vb, tex) = draw::take_flush_stats();
        eprintln!("[fps]   in device: {} | ring flushes {fl} waited {fw:.2}s | uploaded vertices {} MB, textures {} MB", line.join(", "), vb >> 20, tex >> 20);
        m.clear();
        let st = draw::take_stages();
        let line: Vec<String> = st.iter().zip(draw::STAGE_NAMES).map(|(ns, n)| format!("{n} {:.3}s", *ns as f64 * 1e-9)).collect();
        eprintln!("[fps]   draw stages: {}", line.join(", "));
        let [hits, misses, ineligible] = crate::geom::take_stats();
        let used = crate::geom::USED.load(Ordering::Relaxed) >> 20;
        eprintln!("[fps]   geometry cache: hits {hits}, misses {misses}, ineligible {ineligible}, write faults {}, {used} MB used", runtime::watch::take_write_faults());
        let [hits, misses, clean, hashed] = crate::texcache::take_stats();
        eprintln!("[fps]   texture cache: slot hits {hits}, misses {misses}, uploads skipped unwritten {clean}, hashed {hashed}");
        let c = draw::take_counts();
        eprintln!("[fps]   render-pass ends {}, layout transitions {}, opens {}, pipelines built {}", c[0], c[1], c[2], c[3]);
        thread_report();
        *w = Some((std::time::Instant::now(), frame));
    }
}

/// `Swap`: presents the frame.
pub fn swap(c: &mut PPCContext) {
    let front = u(c.r[4]);
    let wptr = mem::r32(t::CP_RB_WPTR);
    if wptr != WPTR_SEEN.swap(wptr, Ordering::Relaxed) && !WPTR_REPORTED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[gpu] guest code submitted PM4 (CP_RB_WPTR moved to {wptr:#x}) at frame {}",
            FRAMES.load(Ordering::Relaxed)
        );
    }
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed);
    cb_stat(frame);
    if std::env::var_os("WN_SWAP_TRACE").is_some() {
        // Debug: which thread presents, and D3D's fence/segment bookkeeping at that moment.
        let d = device();
        let seg = SEGMENT_STATE.load(Ordering::Relaxed);
        let mask = if seg != 0 { mem::r32(d + seg) } else { 0 };
        eprintln!(
            "[gpu] Swap #{frame} front={front:#x} on {} lr={:#x} dev={d:#x} segments={mask:#x} next fence={:#x} mailbox={:#x} wptr={wptr:#x} live={}",
            std::thread::current().name().unwrap_or("?"),
            c.lr as u32,
            mem::r32(d + layout::current().next_fence),
            mem::r32(mem::r32(d + layout::current().fence_mailbox)),
            ring_live()
        );
    }
    if queued() {
        let headers = latch::capture(&[(front, latch::Kind::Texture)][usize::from(front == 0)..]);
        let work = Work::Present { front, headers };
        let job = Job { frame, layout: layout::current(), work };
        let (_, waited) = queue().push_present(job);
        count_wait(&GUEST_WAIT, waited);
    } else {
        drain();
        run_work(frame, Work::Present { front, headers: latch::Set::from([]) });
    }
    c.r[3] = 0;
    complete_fences();
}

/// The present item: the frame's bookkeeping, then the swap chain.
fn exec_present(frame: u64, front: u32) {
    runtime::watch::tick();
    fps_log(frame);
    if let Some(g) = GPU.lock().unwrap().as_mut() {
        let t0 = std::time::Instant::now();
        let r = g.present(frame, front);
        record_time("Present", t0);
        if let Err(e) = r {
            eprintln!("[gpu] present failed at frame {frame}: {e}");
        }
    }
}


// ---------------------------------------------------------------------------------------------------
// Wrapped calls: the guest body ran, these record the result natively. `a` holds r3..r10 as they were
// at the call (the guest body clobbers them), `c.r[3]` is the return value.

fn with_state(f: impl FnOnce(&mut State)) {
    f(STATE.lock().unwrap().get_or_insert_with(State::default));
}

fn u(v: u64) -> u32 {
    v as u32
}

/// `CreateVertexShader(container)` / `CreatePixelShader(container)`: object to container address.
pub fn create_shader(c: &mut PPCContext, a: &[u64; 8]) {
    let (obj, container) = (u(c.r[3]), u(a[0]));
    submit(Work::CreateShader { obj, container });
}

fn exec_create_shader(obj: u32, container: u32) {
    with_state(|s| s.create_shader(obj, container));
    if logging() {
        let g = GPU.lock().unwrap();
        let name = g.as_ref().and_then(|g| g.shader(container)).map_or("?".to_string(), |s| format!("S{}", s.index));
        eprintln!("[gpu] shader object {obj:#x} = container {container:#x} ({name})");
    }
}

/// `CreateVertexDeclaration(pElements)`: the 12-byte elements are copied (the caller's array is temporary).
pub fn create_declaration(c: &mut PPCContext, a: &[u64; 8]) {
    let (obj, p) = (u(c.r[3]), u(a[0]));
    let elems = decode::read_vertex_elements(p);
    if logging() {
        let f: Vec<String> = elems.iter().map(|e| format!("s{} +{} usage {}/{} ty {:#x} fmt {} {:?}", e.stream, e.offset, e.usage, e.usage_index, e.ty, e.format(), crate::res::vertex_format(e.format()))).collect();
        eprintln!("[gpu] declaration {obj:#x}: {}", f.join("; "));
    }
    submit(Work::CreateDecl { obj, elems });
}

/// True for the wrapped setters of a context device: its bindings live in its own device structure (snapshotted
/// by every recorded operation), and the shared bindings are the main device's.
fn on_context(a: &[u64; 8]) -> bool {
    RECORDER.lock().unwrap().is_context(u(a[0]))
}

/// True when a wrapped setter has nothing to record: a context device's bindings are in its own device structure,
/// and on the queued path every binding but the textures is read from the operation's snapshot.
fn ignored_setter(a: &[u64; 8]) -> bool {
    on_context(a) || queued()
}

/// `SetStreamSource(dev, stream, vb, offset, stride, dirtyMask)`.
pub fn set_stream_source(_c: &mut PPCContext, a: &[u64; 8]) {
    if ignored_setter(a) {
        return;
    }
    with_state(|s| s.set_stream(u(a[1]), u(a[2]), u(a[3]), u(a[4])));
}

pub fn set_indices(_c: &mut PPCContext, a: &[u64; 8]) {
    if ignored_setter(a) {
        return;
    }
    with_state(|s| s.indices = u(a[1]));
}

pub fn set_vertex_declaration(_c: &mut PPCContext, a: &[u64; 8]) {
    if ignored_setter(a) {
        return;
    }
    with_state(|s| s.decl = u(a[1]));
}

/// The shader registered for an object that no `CreateXShader` hook saw (Far Cry 3's build inlines the creators):
/// read from the object and translated at run time if it is new (0 when it is not a shader).
fn container_of_object(obj: u32) -> u32 {
    if obj == 0 {
        return 0;
    }
    let mut g = GPU.lock().unwrap();
    g.as_mut().and_then(|g| g.runtime_shader(obj)).unwrap_or(0)
}

/// Records the object's container when it is not known from a `CreateXShader` hook.
fn bind_shader(obj: u32) {
    let frame = frame();
    if STATE.lock().unwrap().as_ref().is_some_and(|s| s.hooked_shader(obj) || s.runtime_fresh(obj, frame)) {
        return;
    }
    let container = container_of_object(obj);
    with_state(|s| s.set_runtime_container(obj, container, frame));
}

pub fn set_vertex_shader(_c: &mut PPCContext, a: &[u64; 8]) {
    if ignored_setter(a) {
        return;
    }
    let obj = u(a[1]);
    bind_shader(obj);
    with_state(|s| s.vs = obj);
}

pub fn set_pixel_shader(_c: &mut PPCContext, a: &[u64; 8]) {
    if ignored_setter(a) {
        return;
    }
    let obj = u(a[1]);
    bind_shader(obj);
    with_state(|s| s.ps = obj);
}

/// `SetTexture(dev, sampler, texture, pendingMask)`.
pub fn set_texture(_c: &mut PPCContext, a: &[u64; 8]) {
    {
        let mut r = RECORDER.lock().unwrap();
        if r.is_context(u(a[0])) {
            r.set_texture(u(a[0]), u(a[1]), u(a[2]));
            return;
        }
    }
    if let Some(t) = TEXTURES.lock().unwrap().get_mut(u(a[1]) as usize) {
        *t = u(a[2]);
    }
}

/// `SetDepthStencilSurface(dev, surface)`.
pub fn set_depth_stencil(_c: &mut PPCContext, a: &[u64; 8]) {
    if on_context(a) {
        return;
    }
    if !queued() {
        with_state(|s| s.depth = u(a[1]));
    }
    if log_frame() {
        eprintln!("[gpu] f{} SetDepthStencilSurface {:#x}", frame(), u(a[1]));
    }
}

/// Internal `SetRenderTarget(dev, index, surface)` (0x98024948).
pub fn set_render_target(_c: &mut PPCContext, a: &[u64; 8]) {
    if on_context(a) {
        return;
    }
    if !queued() {
        with_state(|s| s.set_render_target(u(a[1]), u(a[2])));
    }
    if log_frame() {
        eprintln!("[gpu] f{} SetRenderTarget[{}] {:#x}", frame(), u(a[1]), u(a[2]));
    }
}

// ---------------------------------------------------------------------------------------------------
// Debug log (`WN_GPU_LOG=1`).

/// Frames to log: `WN_GPU_LOG=1` logs frames 1 and 3 (the ones `docs/bootanim.md` describes), any other
/// value is a comma-separated list of frame numbers (`WN_GPU_LOG=1,3,300`); unset or `0`: nothing.
fn log_frames() -> &'static Option<Vec<u64>> {
    static F: OnceLock<Option<Vec<u64>>> = OnceLock::new();
    F.get_or_init(|| {
        let v = std::env::var("WN_GPU_LOG").ok().filter(|v| !v.is_empty() && v != "0")?;
        Some(if v == "1" { vec![1, 3] } else { v.split(',').filter_map(|n| n.trim().parse().ok()).collect() })
    })
}

fn logging() -> bool {
    log_frames().is_some()
}

/// The frame number: that of the item on the GPU thread, else the guest's count of presents.
pub(crate) fn frame() -> u64 {
    ITEM_FRAME.get().unwrap_or_else(|| FRAMES.load(Ordering::Relaxed))
}

pub(crate) fn log_frame() -> bool {
    log_frames().as_ref().is_some_and(|f| f.contains(&frame()))
}

/// The globals `SetViewport` and the default viewport read, as found in the module's data section.
fn log_defaults() {
    // The addresses are the boot animation's; the other modules (dash, xam) have their own data sections.
    if DEVICE_SLOT.get() >> 24 != t::DEFAULT_VIEWPORT >> 24 {
        return;
    }
    let w: Vec<String> = (0..6).map(|i| format!("{:#x}", mem::r32(t::DEFAULT_VIEWPORT + 4 * i))).collect();
    let r: Vec<String> = (0..4).map(|i| format!("{}", mem::r32(t::DEFAULT_RECT + 4 * i) as i32)).collect();
    eprintln!(
        "[gpu] default viewport struct {:#x}: {} (ints x y w h, floats minz maxz as words); default rect {:#x}: {}; half = {}",
        t::DEFAULT_VIEWPORT,
        w.join(" "),
        t::DEFAULT_RECT,
        r.join(" "),
        f32::from_bits(mem::r32(t::HALF))
    );
}

fn shader_name(g: Option<&Gpu>, container: u32) -> String {
    match (container, g.and_then(|g| g.shader(container))) {
        (0, _) => "-".into(),
        (_, Some(s)) => format!("S{}", s.index),
        (c, None) => format!("{c:#x}?"),
    }
}

fn describe_surface(g: Option<&mut Gpu>, obj: u32, depth: bool) -> String {
    if obj == 0 {
        return "none".into();
    }
    let h = decode::read_surface_header(obj);
    let mut s = format!("{obj:#x} {}x{} {}x", h.width, h.height, h.samples());
    if let Some(g) = g {
        match g.surface_image(obj, depth) {
            Ok(i) => {
                let _ = write!(s, " img {:?}", i.format);
            }
            Err(e) => {
                let _ = write!(s, " img error {e}");
            }
        }
    }
    s
}

fn describe_shadows(sh: &Shadows) -> String {
    let (x, y, w, h) = sh.viewport_rect();
    let (z0, z1) = sh.depth_range();
    let (l, tp, r, b) = sh.scissor();
    let (cf, cb, cw) = sh.cull();
    let bl = sh.blend();
    format!(
        "viewport {x},{y} {w}x{h} z {z0}..{z1} (raw {:?}) vte {:#x} scissor {l},{tp}-{r},{b} (tl {:#x} br {:#x}) \
         setviewport_args {:?} rect {:?} | surface_info {:#x} color_info {:#x} depth_info {:#x} | depth z={} w={} {} blend {} {:?} \
         cull f={cf} b={cb} cw={cw} alpha_test={} mask {:#x}",
        sh.vport,
        sh.vte_cntl,
        sh.scissor_tl,
        sh.scissor_br,
        sh.viewport_args,
        sh.rect,
        sh.surface_info,
        sh.color_info,
        sh.depth_info,
        sh.z_enable(),
        sh.z_write(),
        decode::compare_name(sh.z_func()),
        sh.blend_enabled(),
        bl,
        sh.alpha_test(),
        sh.color_mask0()
    )
}

/// One line per consumer call on the logged frames: current surfaces, bound shaders, textures and the
/// register shadows. Creates the Vulkan images of what it mentions (the lookup batch 3 relies on). `dev` is the
/// device structure (live or a snapshot), `r` the call's registers r4..r7.
fn log_consumer_on(name: &str, dev: u32, r: [u32; 4]) {
    if !log_frame() {
        return;
    }
    sync_surfaces(dev);
    let mut st = STATE.lock().unwrap();
    let st = st.get_or_insert_with(State::default);
    let mut g = GPU.lock().unwrap();
    // The state recorded by the wrapped setters must agree with the device structure.
    let rt0_dev = mem::r32(dev + layout::current().render_targets);
    let ds_dev = mem::r32(dev + layout::current().depth_stencil);
    let rt0 = describe_surface(g.as_mut(), st.render_targets[0], false);
    let ds = describe_surface(g.as_mut(), st.depth, true);
    let (vs, ps) = (shader_name(g.as_ref(), st.vs_container()), shader_name(g.as_ref(), st.ps_container()));
    let mut tex = String::new();
    if let Some(sh) = g.as_ref().and_then(|g| g.shader(st.ps_container())) {
        let slots: Vec<u32> = sh.meta.samplers.iter().map(|s| s.fetch_constant).collect();
        let ps_index = sh.index;
        for slot in slots {
            let obj = st.texture(slot);
            if obj == 0 {
                continue;
            }
            let f = decode::read_fetch_constant(dev, slot);
            let img = g.as_mut().map(|g| g.texture_image(obj).map(|i| format!("{:?}", i.format)).unwrap_or_else(|e| e));
            if std::env::var("WN_DUMP_PS").ok().and_then(|v| v.parse::<u32>().ok()).is_some_and(|n| n == ps_index) || std::env::var("WN_DUMP_FMT").ok().and_then(|v| v.parse::<u32>().ok()).is_some_and(|n| n == f.format) {
                if let Some(g) = g.as_mut() {
                    let _ = g.dump_image(obj, frame());
                }
            }
            let _ = write!(tex, " t{slot}={obj:#x} {}x{} fmt {} tiled {} {:?}/{:?} {:?} {:?}", f.width, f.height, f.format, f.tiled, f.mag, f.min, f.clamp[0], img.unwrap_or_default());
        }
    }
    eprintln!(
        "[gpu] f{} {name} r4..r7={:#x} {:#x} {:#x} {:#x} | rt0 {rt0} (dev {rt0_dev:#x}) ds {ds} (dev {ds_dev:#x}) | vs {vs} ps {ps} |{tex}",
        frame(),
        r[0],
        r[1],
        r[2],
        r[3]
    );
    eprintln!("[gpu]    {}", describe_shadows(&Shadows::read(dev)));
    // The float constants the bound shaders declare (first 4 of each), read from the device structure.
    for (label, container, consts) in [("vs", st.vs_container(), decode::read_vs_constants(dev)), ("ps", st.ps_container(), decode::read_ps_constants(dev))] {
        if let Some(sh) = g.as_ref().and_then(|g| g.shader(container)) {
            let v: Vec<String> = sh.meta.float_constants.iter().take(if std::env::var_os("WN_GPU_ALLC").is_some() { 64 } else { 4 }).map(|(r, n)| format!("c{r} {n}={:?}", consts[*r as usize % 256])).collect();
            eprintln!("[gpu]    {label} constants: {}", v.join("; "));
        }
    }
}

/// Prints an error once per distinct message (draws repeat every frame).
pub fn warn_once(msg: &str) {
    static SEEN: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);
    if SEEN.lock().unwrap().get_or_insert_with(Default::default).insert(msg.to_string()) {
        eprintln!("[gpu] {msg}");
    }
}

/// Runs `f` on the device with the recorded bindings; errors are reported once.
pub(crate) fn record_time(what: &str, t0: std::time::Instant) {
    if fps_on() {
        let mut m = TIMES.lock().unwrap();
        let e = m.entry(what.to_string()).or_insert((0, 0.0));
        e.0 += 1;
        e.1 += t0.elapsed().as_secs_f64();
    }
}

fn with_gpu(what: &str, f: impl FnOnce(&mut Gpu, &State) -> Result<(), String>) {
    let tl = std::time::Instant::now();
    let mut st = STATE.lock().unwrap();
    let st = st.get_or_insert_with(State::default);
    let mut g = GPU.lock().unwrap();
    record_time("lockwait", tl);
    if let Some(g) = g.as_mut() {
        let t0 = std::time::Instant::now();
        let r = f(g, st);
        if fps_on() {
            let mut m = TIMES.lock().unwrap();
            let e = m.entry(what.to_string()).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += t0.elapsed().as_secs_f64();
        }
        if let Err(e) = r {
            if log_frame() {
                eprintln!("[gpu] f{} FAILED {what}: {e}", frame());
            }
            warn_once(&format!("{what}: {e}"));
        }
    }
}

fn read_rects(count: u32, p: u32) -> Vec<draw::Rect> {
    if p == 0 {
        return Vec::new();
    }
    (0..count.min(64))
        .map(|i| {
            let a = p + 16 * i;
            (mem::r32(a) as i32, mem::r32(a + 4) as i32, mem::r32(a + 8) as i32, mem::r32(a + 12) as i32)
        })
        .collect()
}

/// `Clear(dev, count, rects, flags, color, z, stencil)`. A float argument also takes up its general register: z is
/// in f1, r8 holds leftovers and the stencil value is in r9 (callers of guest `0x9802ACE8` never set r8).
pub fn clear(c: &mut PPCContext) {
    let (rects, flags, colour, z) = (read_rects(u(c.r[4]), u(c.r[5])), u(c.r[6]), u(c.r[7]), c.f[1] as f32);
    let stencil = u(c.r[9]);
    clear_call(c, "Clear", rects, flags, draw::d3dcolor(colour), z, stencil);
}

/// `ClearF(dev, flags, rect, pColor (D3DVECTOR4), z, stencil)`: the float clear `Clear` wraps, which a title also
/// calls directly (Far Cry 3 clears its HDR particle targets with it). The stencil value is in r8 (z, in f1, takes r7).
pub fn clear_f(c: &mut PPCContext) {
    let (flags, z, p, stencil) = (u(c.r[4]), c.f[1] as f32, u(c.r[6]), u(c.r[8]));
    let rects = read_rects(u32::from(u(c.r[5]) != 0), u(c.r[5]));
    let colour = if p == 0 { [0.0; 4] } else { std::array::from_fn(|i| f32::from_bits(mem::r32(p + 4 * i as u32))) };
    clear_call(c, "ClearF", rects, flags, colour, z, stencil);
}

fn clear_call(c: &mut PPCContext, name: &'static str, rects: Vec<draw::Rect>, flags: u32, colour: [f32; 4], z: f32, stencil: u32) {
    if record_with(u(c.r[3]), |snap, _| Op::Clear { rects: rects.clone(), flags, colour, z, stencil, dev: Dev::Snap(snap, latch::Set::from([])) }) {
        c.r[3] = 0;
        return;
    }
    direct(name, c, |dev, _| Op::Clear { rects, flags, colour, z, stencil, dev });
}

/// The `D3DVECTOR4` (big-endian floats r, g, b, a) at `p` as a `D3DCOLOR` (ARGB); 0 for a null pointer.
fn colour_at(p: u32) -> u32 {
    if p == 0 {
        return 0;
    }
    let ch = |k: u32| ((f32::from_bits(mem::r32(p + 4 * k)).clamp(0.0, 1.0) * 255.0 + 0.5) as u32) & 0xFF;
    ch(3) << 24 | ch(0) << 16 | ch(1) << 8 | ch(2)
}

/// `BeginTiling(dev, flags, tileCount, tileRects, pClearColor (D3DVECTOR4), z, stencil)`. Flag bit 0 is
/// `D3DTILING_SKIP_FIRST_TILE_CLEAR` (guest `0x9802B038`: it skips the clear of the first tile). The pair of tiles is
/// one 1280x720 target here and is always cleared: the animation passes 1 after its first frame, relying on its
/// background quad to overwrite colour and depth, so a clear is harmless there; Far Cry 3's G-buffer passes 1 every
/// frame and draws on the depth it holds (reversed z, gequal), so without the clear the depth of an earlier frame
/// rejects every draw of a scene with no sky (its depth resolves to 1.0 everywhere and the G-buffer stays black).
pub fn begin_tiling(c: &mut PPCContext) {
    let (flags, tiles, z) = (u(c.r[4]), read_rects(u(c.r[5]), u(c.r[6])), c.f[1] as f32);
    let (p, stencil) = (u(c.r[7]), u(c.r[9])); // r8 is shadowed by z (f1)
    if log_frame() {
        eprintln!("[gpu]    tiling tiles {tiles:?} flags {flags:#x} z {z} stencil {stencil:#x} clearcolour ptr {p:#x}");
    }
    let colour = colour_at(p);
    direct("BeginTiling", c, |dev, _| Op::BeginTiling { tiles, colour, z, stencil, dev });
}

/// `EndTiling(dev, flags, resolveRects, destTexture, ...)`.
pub fn end_tiling(c: &mut PPCContext) {
    let dest = u(c.r[6]);
    direct("EndTiling", c, |dev, _| Op::EndTiling { dest, dev });
}

/// `Resolve(dev, flags, srcRect, destTexture, destPoint, level, face, clearColor, z, stencil, params)`: the stencil
/// value is the tenth argument, on the stack at `r1+0x5C` (z, in f1, shadows the slot before it). XDK 2135 passes the
/// same arguments (its call at guest 0x82032F70).
pub fn resolve(c: &mut PPCContext) {
    let (flags, dest, z) = (u(c.r[4]), u(c.r[6]), c.f[1] as f32);
    let clear_colour = if layout::current().resolve_clear_colour_pointer { colour_at(u(c.r[10])) } else { u(c.r[10]) };
    let stencil = mem::r32(u(c.r[1]) + 0x5C);
    let rect = read_rects(1, u(c.r[5])).first().copied();
    // pDestPoint (two big-endian words, x then y): where the source rectangle lands in the texture; null = origin.
    let at = match u(c.r[7]) {
        0 => (0, 0),
        p => (mem::r32(p), mem::r32(p + 4)),
    };
    if record_with(u(c.r[3]), |snap, _| Op::Resolve { flags, dest, rect, at, clear_colour, z, stencil, dev: Dev::Snap(snap, latch::Set::from([])) }) {
        c.r[3] = 0;
        return;
    }
    direct("Resolve", c, |dev, _| Op::Resolve { flags, dest, rect, at, clear_colour, z, stencil, dev });
}

fn exec_resolve(flags: u32, dest: u32, rect: Option<draw::Rect>, at: (u32, u32), clear_colour: u32, z: f32, stencil: u32) {
    with_gpu("Resolve", |g, st| {
        g.resolve(st, flags, dest, rect, at)?;
        // D3DRESOLVE_CLEARRENDERTARGET / CLEARDEPTHSTENCIL. During predicted tiling the tile loop is replayed by D3D
        // on the console; here the scene is drawn once into the whole tile buffer, so a per-tile clear would wipe
        // the tiles still to be resolved.
        if flags & 0x300 != 0 && !g.tiling() {
            g.clear(st, &[], if flags & 0x100 != 0 { 0xF } else { 0 } | if flags & 0x200 != 0 { 0x30 } else { 0 }, draw::d3dcolor(clear_colour), z, stencil)?;
        }
        Ok(())
    });
}

static DRAW_COUNTS: Mutex<Option<std::collections::BTreeMap<String, u64>>> = Mutex::new(None);
/// Replaces the render targets and depth surface recorded by the wrapped setters with the device's slots: the
/// hooks also fire for save/restore copies that never reach the device (a shadow pass drawing with the
/// viewport of its 768x768 depth map was sent to the 880x704 G-buffer).
fn sync_surfaces(dev: u32) {
    let l = layout::current();
    let rts: [u32; 4] = std::array::from_fn(|i| mem::r32(dev + l.render_targets + 4 * i as u32));
    let ds = mem::r32(dev + l.depth_stencil);
    with_state(|s| {
        s.render_targets = rts;
        s.depth = ds;
    });
}

/// Replaces the shader, declaration and stream bindings recorded by the wrapped setters with what the device
/// structure holds: the guest also binds by storing the slots directly, which the hooks never see.
fn sync_bindings(dev: u32) {
    sync_surfaces(dev);
    let l = layout::current();
    let (vs, ps) = (mem::r32(dev + l.vertex_shader), mem::r32(dev + l.pixel_shader));
    for obj in [vs, ps] {
        bind_shader(obj);
    }
    with_state(|s| {
        s.vs = vs;
        s.ps = ps;
        s.decl = mem::r32(dev + l.vertex_decl);
        for i in 0..16u32 {
            let vb = mem::r32(dev + l.stream_vb + l.stream_vb_step * i);
            let stride = 4 * u32::from(mem::r8(dev + l.stream_stride + i));
            let offset = match l.stream_offset {
                StreamOffset::At(o) => mem::r32(dev + o + 8 * i),
                StreamOffset::Remaining(o) => {
                    let size = if vb == 0 { 0 } else { decode::vertex_buffer_words(vb)[1] };
                    let left = mem::r32(dev + o - 8 * i);
                    size.saturating_sub(left)
                }
            };
            s.set_stream(i, vb, offset, stride);
        }
    });
}

/// A pointer to the caller's vertices is only good until the call returns: keep a copy.
fn copy_user_data(src: Source) -> Option<Vec<u8>> {
    match src {
        Source::UserData { count, data, stride } => mem::try_read_bytes(data, count.saturating_mul(stride).min(REPLAY_VERTICES) as usize),
        _ => None,
    }
}

fn draw_call(name: &'static str, c: &mut PPCContext, prim: u32, src: Source) {
    let t0 = std::time::Instant::now();
    let dev_arg = u(c.r[3]);
    if record_with(dev_arg, |snap, tex| Op::Draw { name, prim, src, up: copy_user_data(src), dev: Dev::Snap(snap, latch::Set::from([])), tex }) {
        record_time("record", t0);
        c.r[3] = 0;
        return;
    }
    CB_DIRECT.fetch_add(1, Ordering::Relaxed);
    direct(name, c, |dev, queued| {
        let tex = *TEXTURES.lock().unwrap();
        // The synchronous path draws before the call returns, from the caller's memory.
        let up = if queued { copy_user_data(src) } else { None };
        Op::Draw { name, prim, src, up, dev, tex }
    });
}

fn exec_draw(name: &str, dev: u32, prim: u32, src: Source) {
    with_gpu(name, |g, st| {
        if logging() {
            let k = format!("{name} {} {}", shader_name(Some(g), st.vs_container()), shader_name(Some(g), st.ps_container()));
            *DRAW_COUNTS.lock().unwrap().get_or_insert_with(Default::default).entry(k).or_insert(0) += 1;
        }
        g.draw(st, dev, prim, src)
    });
}

// ---------------------------------------------------------------------------------------------------
// Command buffers (`crate::cmdbuf`).

/// The device structure an operation reads.
enum Dev {
    /// The guest's own, at this address (the synchronous path: the operation runs before the call returns).
    Live(u32),
    /// A copy made at the call: execution puts it in guest memory (`ReplayScratch`) and passes that address to the
    /// consumers where they expect the device. With it, the headers of the objects the operation names ([`Op::latch`]).
    Snap(Snap, latch::Set),
}

/// One operation, direct or recorded in a command buffer.
enum Op {
    /// `up`: the vertices of a draw from a user pointer (`src` then holds no address).
    Draw { name: &'static str, prim: u32, src: Source, up: Option<Vec<u8>>, dev: Dev, tex: [u32; 16] },
    Clear { rects: Vec<draw::Rect>, flags: u32, colour: [f32; 4], z: f32, stencil: u32, dev: Dev },
    Resolve { flags: u32, dest: u32, rect: Option<draw::Rect>, at: (u32, u32), clear_colour: u32, z: f32, stencil: u32, dev: Dev },
    /// Direct only (never recorded), as `EndTiling`.
    BeginTiling { tiles: Vec<draw::Rect>, colour: u32, z: f32, stencil: u32, dev: Dev },
    EndTiling { dest: u32, dev: Dev },
}

impl Op {
    fn dev(&self) -> &Dev {
        match self {
            Op::Draw { dev, .. } | Op::Clear { dev, .. } | Op::Resolve { dev, .. } | Op::BeginTiling { dev, .. } | Op::EndTiling { dev, .. } => dev,
        }
    }

    /// Copies the headers of what a snapshot operation names: its textures, targets, buffers and Resolve destination.
    fn latch(&mut self) {
        use latch::Kind;
        let mut objects = [(0, Kind::Buffer); 40];
        let mut n = 0;
        let mut add = |obj: u32, kind| {
            if obj != 0 {
                objects[n] = (obj, kind);
                n += 1;
            }
        };
        let (snap, dest, tex, draws) = match self {
            Op::Draw { dev: Dev::Snap(s, _), tex, .. } => (&*s, 0, Some(*tex), true),
            Op::Clear { dev: Dev::Snap(s, _), .. } | Op::BeginTiling { dev: Dev::Snap(s, _), .. } => (&*s, 0, None, false),
            Op::Resolve { dev: Dev::Snap(s, _), dest, .. } | Op::EndTiling { dev: Dev::Snap(s, _), dest } => (&*s, *dest, None, false),
            _ => return,
        };
        let l = layout::current();
        let word = |o: u32| snap_word(snap, o);
        for i in 0..4 {
            add(word(l.render_targets + 4 * i), Kind::Surface);
        }
        add(word(l.depth_stencil), Kind::Surface);
        add(dest, Kind::Texture);
        if draws {
            for i in 0..16 {
                add(word(l.stream_vb + l.stream_vb_step * i), Kind::Buffer);
            }
            add(l.index_buffer.map_or(0, word), Kind::Buffer);
            tex.into_iter().flatten().for_each(|t| add(t, Kind::Texture));
        }
        let set = latch::capture(&objects[..n]);
        if let Op::Draw { dev: Dev::Snap(_, s), .. }
        | Op::Clear { dev: Dev::Snap(_, s), .. }
        | Op::Resolve { dev: Dev::Snap(_, s), .. }
        | Op::BeginTiling { dev: Dev::Snap(_, s), .. }
        | Op::EndTiling { dev: Dev::Snap(_, s), .. } = self
        {
            *s = set;
        }
    }
}

/// A copy of a device structure, shared by the consecutive operations that saw it unchanged.
type Snap = std::sync::Arc<Vec<u8>>;

fn snap_word(snap: &[u8], o: u32) -> u32 {
    u32::from_be_bytes(snap[o as usize..o as usize + 4].try_into().unwrap())
}

/// How much of the device structure the consumers read (the last field is the vertex shader slot, `dev + 0x3310`;
/// only the 17559 layout has command buffers).
const SNAPSHOT_SIZE: u32 = 0x3400;

fn cb_log() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WN_CB_LOG").is_some())
}

fn thread_name() -> String {
    format!("{} (tid {})", std::thread::current().name().unwrap_or("?"), unsafe { libc::gettid() })
}

/// Appends the operation `make` builds to the recording of `dev`, if it has one (false: it does not, and the call
/// runs now). `make` gets the device snapshot, shared with the previous operation while the device structure is
/// unchanged, and the texture objects bound on the device (a context's own, the shared ones for any other).
fn record_with(dev: u32, make: impl FnOnce(Snap, [u32; 16]) -> Op) -> bool {
    if !RECORDER.lock().unwrap().is_recording(dev) {
        return false;
    }
    let Some(now) = mem::try_read_bytes(dev, SNAPSHOT_SIZE as usize) else { return false };
    let mut r = RECORDER.lock().unwrap();
    let tex = if r.is_context(dev) { r.textures(dev) } else { *TEXTURES.lock().unwrap() };
    let Some(rec) = r.recording_mut(dev) else { return false };
    let snap = match &rec.last_snapshot {
        Some(last) if **last == now => last.clone(),
        _ => {
            let s = Snap::new(now);
            rec.last_snapshot = Some(s.clone());
            s
        }
    };
    let mut op = make(snap, tex);
    op.latch();
    r.push(dev, op);
    CB_RECORDED.fetch_add(1, Ordering::Relaxed);
    true
}

/// Guest memory that stands in for a copied device (and user-pointer vertices): one set, used by the GPU thread, or
/// under `DRAW` once the queue is empty.
struct ReplayScratch {
    dev: u32,
    vertices: u32,
}
const REPLAY_VERTICES: u32 = 0x40_0000;

fn replay_scratch() -> &'static ReplayScratch {
    static S: OnceLock<ReplayScratch> = OnceLock::new();
    S.get_or_init(|| ReplayScratch { dev: mem::sys_alloc(SNAPSHOT_SIZE, 0x1000), vertices: mem::sys_alloc(REPLAY_VERTICES, 0x1000) })
}

/// `BeginCommandBuffer(dev, cb, flags, inherit, persist, tiles, tileCount)`: the guest body ran (it initialises the
/// buffer and the device); from here the context's drawing is recorded. The game passes no inherited or persistent
/// state tags, so the buffer holds everything its draws need.
pub fn begin_command_buffer(_c: &mut PPCContext, a: &[u64; 8]) {
    let (dev, cb) = (u(a[0]), u(a[1]));
    RECORDER.lock().unwrap().begin(dev, cb);
    CB_BEGUN.fetch_add(1, Ordering::Relaxed);
    if cb_log() {
        eprintln!("[cb] f{} Begin dev {dev:#x} cb {cb:#x} flags {:#x} inherit {:#x} persist {:#x} on {}", frame(), u(a[2]), u(a[3]), u(a[4]), thread_name());
    }
}

/// `EndCommandBuffer(dev)`: the recording is the buffer's list from now on.
pub fn end_command_buffer(_c: &mut PPCContext, a: &[u64; 8]) {
    let dev = u(a[0]);
    let n = RECORDER.lock().unwrap().end(dev);
    CB_ENDED.fetch_add(1, Ordering::Relaxed);
    CB_ENDED_OPS.fetch_add(n.unwrap_or(0) as u64, Ordering::Relaxed);
    if cb_log() {
        eprintln!("[cb] f{} End dev {dev:#x} ops {n:?} on {}", frame(), thread_name());
    }
}

/// `RunCommandBuffers(parent, children, predication, count, flags)`: the guest body writes indirect-buffer calls into
/// the parent buffer's ring space; here the parent keeps the child list, to execute when it is submitted. Predicated
/// runs (one per tile on the console) draw once: the scene goes into the whole tile buffer.
pub fn run_command_buffers(_c: &mut PPCContext, a: &[u64; 8]) {
    let (parent, cbs, count) = (u(a[0]), u(a[1]), u(a[3]).min(64));
    let children: Vec<u32> = (0..count).map(|i| mem::r32(cbs + 4 * i)).collect();
    let found = RECORDER.lock().unwrap().run(parent, &children);
    RUN_ARRIVED.notify_all();
    CB_RUNS.fetch_add(1, Ordering::Relaxed);
    if found != children.len() {
        CB_RUN_MISSING.fetch_add((children.len() - found) as u64, Ordering::Relaxed);
        warn_once("RunCommandBuffers: a buffer was never recorded");
    }
    if cb_log() {
        eprintln!("[cb] f{} Run parent {parent:#x} children {children:x?} predication {:#x} flags {:#x} on {}", frame(), u(a[2]), u(a[4]), thread_name());
    }
}

/// How long a submit waits for the job that runs its parent.
const RUN_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// The game's job submit (`SubmitJob(frame, index)`, run before its body): the main thread submits a job's parent buffer
/// before the job has run its children into it, and the console's GPU waits for them in the ring. The submit itself
/// cannot wait on this path (the game calls it holding the job's lock, which the job's run takes), so the wait is
/// here, before the lock. Returns false: the game's body runs.
pub fn wait_job_run(c: &mut PPCContext) -> bool {
    let (frame_obj, index) = (u(c.r[3]), u(c.r[4]));
    let jobs = mem::r32(frame_obj + 240);
    let job = if jobs == 0 { 0 } else { mem::r32(jobs + 4 * index) };
    if job == 0 {
        return false;
    }
    let parent = mem::r32(job + 8);
    let t0 = std::time::Instant::now();
    let arrived = crate::cmdbuf::wait_fresh(&RECORDER, &RUN_ARRIVED, parent, RUN_WAIT);
    record_time("job wait", t0);
    if !arrived {
        CB_WAIT_LATE.fetch_add(1, Ordering::Relaxed);
    }
    if !arrived && cb_log() {
        eprintln!("[cb] f{} job {job:#x} (parent {parent:#x}) was not run within 500 ms on {}", frame(), thread_name());
    }
    false
}

/// `SubmitCommandBuffer(dev, parent, flags, ...)` (the XDK's `RunCommandBuffer` on the main device): the parent's
/// children execute now, on the calling thread, in the order of the main thread's own calls. A parent not run yet is
/// waited for: the game also submits its jobs' parents without `SubmitJob` (Far Cry 3's deferred lighting, submitted
/// ahead of the jobs that build its tile lists).
pub fn submit_command_buffer(c: &mut PPCContext, a: &[u64; 8]) {
    let parent = u(a[1]);
    let t0 = std::time::Instant::now();
    let (list, ran) = crate::cmdbuf::submit_when_run(&RECORDER, &RUN_ARRIVED, parent, RUN_WAIT);
    record_time("run wait", t0);
    if !ran {
        CB_WAIT_LATE.fetch_add(1, Ordering::Relaxed);
    }
    let Some(list) = list else {
        CB_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        {
            let lr = c.lr as u32;
            let known = RECORDER.lock().unwrap().knows(parent);
            let lr = if known { lr } else { lr | 1 }; // odd: a parent no Run ever named
            let mut v = CB_EMPTY_BY_LR.lock().unwrap();
            match v.iter_mut().find(|e| e.0 == lr) {
                Some(e) => e.1 += 1,
                None => v.push((lr, 1)),
            }
        }
        if cb_log() {
            eprintln!("[cb] f{} Submit parent {parent:#x}: no run since the last submit, nothing to execute on {}", frame(), thread_name());
        }
        return;
    };
    let (buffers, n) = (list.len(), list.iter().map(|b| b.ops.len()).sum::<usize>());
    CB_SUBMITS.fetch_add(1, Ordering::Relaxed);
    if queued() {
        let reads = check_on().then(|| list.iter().flat_map(|b| b.ops.iter()).map(draw_reads).collect());
        push(Work::Submit { list, reads });
    } else {
        let _d = DRAW.lock().unwrap();
        drain();
        run_work(frame(), Work::Submit { list, reads: None });
    }
    if cb_log() {
        eprintln!("[cb] f{} Submit parent {parent:#x} buffers {buffers} ops {n} flags {:#x} {:#x} {:#x} on {}", frame(), u(a[2]), u(a[3]), u(a[4]), thread_name());
    }
}

/// `WN_CB_STAT=1`: one line every 50 frames with the command-buffer counters of those frames.
fn cb_stat(frame: u64) {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("WN_CB_STAT").is_some()) || !frame.is_multiple_of(50) {
        return;
    }
    let now = [
        CB_BEGUN.load(Ordering::Relaxed),
        CB_ENDED.load(Ordering::Relaxed),
        CB_ENDED_OPS.load(Ordering::Relaxed),
        CB_RECORDED.load(Ordering::Relaxed),
        CB_RUNS.load(Ordering::Relaxed),
        CB_RUN_MISSING.load(Ordering::Relaxed),
        CB_SUBMITS.load(Ordering::Relaxed),
        CB_TIMEOUTS.load(Ordering::Relaxed),
        CB_REPLAYED.load(Ordering::Relaxed),
        CB_WAIT_LATE.load(Ordering::Relaxed),
        CB_DIRECT.load(Ordering::Relaxed),
        0,
    ];
    let mut last = CB_STAT_LAST.lock().unwrap();
    let d: Vec<u64> = (0..12).map(|i| now[i] - last[i]).collect();
    *last = now;
    let (lost, over) = {
        let r = RECORDER.lock().unwrap();
        (r.lost_unrun, r.run_overwritten)
    };
    let lr: Vec<String> = CB_EMPTY_BY_LR.lock().unwrap().iter().map(|(l, n)| format!("{l:#x}:{n}")).collect();
    eprintln!(
        "[cbstat] f{frame} /50f: begun {} ended {} (ops {}) recorded {} | runs {} (children missing {}) submits {} empty {} replayed {} | wait-expired {} direct-draws {} | cumulative lost-unrun buffers {} ops {}, runs overwritten before a submit {} (ops {}) | empty (odd lr: parent never run) by lr [{}]",
        d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7], d[8], d[9], d[10], lost.0, lost.1, over.0, over.1, lr.join(" ")
    );
}

/// What a direct call is, for its log line and its draw stage clocks: the name and the registers r4..r7.
type Direct = (&'static str, [u32; 4]);

/// Runs one operation on the device (the GPU thread, or the calling thread on the synchronous path). `direct` is
/// none for an operation replayed from a command buffer.
fn run_op(op: &Op, direct: Option<Direct>) {
    let scratch = replay_scratch();
    let dev = match op.dev() {
        Dev::Live(a) => *a,
        Dev::Snap(snap, _) => {
            // A draw reads the two constant blocks from the snapshot itself (`State::snapshot`): they are most of it,
            // and copying them for every operation was a tenth of the thread's time. The logs read them all.
            if matches!(op, Op::Draw { .. }) && !log_frame() && !logging() && !crate::passes::active() {
                for r in outside_constants(layout::current()) {
                    mem::write_bytes(scratch.dev + r.start as u32, &snap[r]);
                }
            } else {
                mem::write_bytes(scratch.dev, snap);
            }
            scratch.dev
        }
    };
    let log = || {
        if let Some((name, r)) = direct {
            log_consumer_on(name, dev, r);
        }
    };
    match op {
        Op::Draw { name, prim, src, up, tex, .. } => {
            let src = match (src, up) {
                (Source::UserData { count, stride, .. }, Some(bytes)) => {
                    mem::write_bytes(scratch.vertices, bytes);
                    Source::UserData { count: *count, data: scratch.vertices, stride: *stride }
                }
                (s, _) => *s,
            };
            let t0 = std::time::Instant::now();
            let mut lap = direct.map(|_| draw::Lap::new());
            sync_bindings(dev);
            with_state(|s| {
                s.tex_override = Some(*tex);
                if let Dev::Snap(snap, _) = op.dev() {
                    s.snapshot = Some(snap.clone());
                }
            });
            match direct {
                Some(_) => log(),
                None if log_frame() => log_consumer_on(&format!("cb:{name} {prim} {src:?}"), dev, [0; 4]),
                None => {}
            }
            if let Some(lap) = lap.as_mut() {
                lap.lap(10);
                record_time("sync", t0);
            }
            exec_draw(name, dev, *prim, src);
            with_state(|s| {
                s.tex_override = None;
                s.snapshot = None;
            });
        }
        Op::Clear { rects, flags, colour, z, stencil, .. } => {
            log();
            sync_surfaces(dev);
            with_gpu("Clear", |g, st| g.clear(st, rects, *flags, *colour, *z, *stencil));
        }
        Op::Resolve { flags, dest, rect, at, clear_colour, z, stencil, .. } => {
            log();
            sync_surfaces(dev);
            exec_resolve(*flags, *dest, *rect, *at, *clear_colour, *z, *stencil);
        }
        Op::BeginTiling { tiles, colour, z, stencil, .. } => {
            log();
            sync_surfaces(dev);
            with_gpu("BeginTiling", |g, st| g.begin_tiling(st, tiles, true, *colour, *z, *stencil));
        }
        Op::EndTiling { dest, .. } => {
            log();
            with_gpu("EndTiling", |g, _| g.end_tiling(*dest));
        }
    }
}

/// The parts of a device snapshot around the vertex and pixel constant blocks.
fn outside_constants(l: &layout::Layout) -> [std::ops::Range<usize>; 3] {
    let block = draw::UBO_SIZE;
    let (vs, ps) = (l.vs_constants as usize, l.ps_constants as usize);
    [0..vs, vs + block..ps, ps + block..SNAPSHOT_SIZE as usize]
}

// ---------------------------------------------------------------------------------------------------
// The GPU thread (`docs/gpu-thread.md`, `crate::exec`): with a live ring, the native work of every call runs on
// `gpu-exec` in call order, and the command processor holds back the fences of what it has not done yet.

/// What one item of the queue asks for.
enum Work {
    /// A direct call; `reads`: see `WN_GPU_THREAD_CHECK`.
    Op { op: Op, call: Direct, reads: Option<Vec<Read>> },
    /// A submitted parent: the buffers to replay, and with the check what each operation reads.
    Submit { list: Vec<std::sync::Arc<Buffer<Op>>>, reads: Option<Vec<Option<Vec<Read>>>> },
    Present { front: u32, headers: latch::Set },
    CreateShader { obj: u32, container: u32 },
    CreateDecl { obj: u32, elems: Vec<decode::VertexElement> },
}

/// A piece of work with what the calling thread knew: its frame number and its D3D build.
struct Job {
    frame: u64,
    layout: &'static layout::Layout,
    work: Work,
}

/// How many items may wait in the queue.
const QUEUE_LIMIT: usize = 8192;

thread_local! {
    /// The frame of the item `gpu-exec` is running.
    static ITEM_FRAME: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Nanoseconds the guest (present bound, full queue) and `gpu-cp` waited for `gpu-exec` since the last report.
static GUEST_WAIT: AtomicU64 = AtomicU64::new(0);
static CP_WAIT: AtomicU64 = AtomicU64::new(0);
static QUEUE: OnceLock<Queue<Job>> = OnceLock::new();

/// Whether the calling thread's native work goes through the queue: the ring is live (else the fence mailbox is
/// written by the calls themselves) and its D3D build has a verified snapshot. `WN_NO_GPU_THREAD=1`: never.
fn queued() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    !*OFF.get_or_init(|| std::env::var_os("WN_NO_GPU_THREAD").is_some()) && layout::current().build == t::LAYOUT.build && ring_live()
}

thread_local! {
    /// Number of the queue item the thread is running; on the synchronous path, one no look at memory covers.
    static ITEM: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// Where the work running stands against the guest, taken before guest memory is read.
#[derive(Clone, Copy)]
pub(crate) struct Stamp {
    /// Number of the item running.
    pub item: u64,
    /// Number of the last item queued. What the guest wrote before queuing one is visible from here on, so
    /// what is read now serves every item up to this one: their data was written before their calls.
    pub queued: u64,
}

pub(crate) fn stamp() -> Stamp {
    Stamp { item: ITEM.get(), queued: QUEUE.get().map_or(0, Queue::enqueued) }
}

/// The queue, with its consumer started on first use.
fn queue() -> &'static Queue<Job> {
    QUEUE.get_or_init(|| {
        std::thread::Builder::new()
            .name("gpu-exec".into())
            .stack_size(16 << 20)
            .spawn(|| {
                let q = queue();
                loop {
                    let (seq, job) = q.pop();
                    ITEM.set(seq);
                    let run = std::panic::AssertUnwindSafe(|| {
                        layout::set(job.layout);
                        ITEM_FRAME.set(Some(job.frame));
                        run_work(job.frame, job.work);
                    });
                    if std::panic::catch_unwind(run).is_err() {
                        // A dead consumer would hang the guest.
                        eprintln!("[gpu] gpu-exec panicked: giving up");
                        std::process::abort();
                    }
                    q.done(seq);
                }
            })
            .expect("gpu-exec thread");
        Queue::new(QUEUE_LIMIT)
    })
}

fn count_wait(counter: &AtomicU64, waited: std::time::Duration) {
    counter.fetch_add(waited.as_nanos() as u64, Ordering::Relaxed);
}

fn push(work: Work) {
    // Noted under the number the item is about to get, so that no lock slips between the two.
    let next = queue().enqueued() + 1;
    match &work {
        Work::Op { op, .. } => note_pending(next, std::iter::once(op)),
        Work::Submit { list, .. } => note_pending(next, list.iter().flat_map(|b| b.ops.iter())),
        _ => {}
    }
    let job = Job { frame: frame(), layout: layout::current(), work };
    let (_, waited) = queue().push(job);
    count_wait(&GUEST_WAIT, waited);
}

/// Waits until nothing is queued: the synchronous path never runs while items are pending.
fn drain() {
    if let Some(q) = QUEUE.get() {
        count_wait(&GUEST_WAIT, q.wait(q.enqueued()));
    }
}

/// Queues `work`, or runs it now on the synchronous path.
fn submit(work: Work) {
    if queued() {
        push(work);
    } else {
        drain();
        run_work(frame(), work);
    }
}

/// The device structure as it is now, shared with the previous direct operation of the device while unchanged.
fn snapshot(dev: u32) -> Snap {
    static LAST: Mutex<Vec<(u32, Snap)>> = Mutex::new(Vec::new());
    // SAFETY: the device structure is mapped guest memory, longer than the snapshot; its owner is the calling thread.
    let now = unsafe { std::slice::from_raw_parts(mem::ptr(dev), SNAPSHOT_SIZE as usize) };
    let mut last = LAST.lock().unwrap();
    match last.iter_mut().find(|e| e.0 == dev) {
        Some((_, s)) if s.as_slice() == now => s.clone(),
        Some((_, s)) => {
            *s = Snap::new(now.to_vec());
            s.clone()
        }
        None => {
            let s = Snap::new(now.to_vec());
            last.push((dev, s.clone()));
            s
        }
    }
}

/// A call of the main device: `make` builds its operation from the device (and is told whether it is queued).
fn direct(name: &'static str, c: &mut PPCContext, make: impl FnOnce(Dev, bool) -> Op) {
    let regs = [c.r[4] as u32, c.r[5] as u32, c.r[6] as u32, c.r[7] as u32];
    let dev = device();
    if dev != 0 && queued() {
        let t0 = std::time::Instant::now();
        let mut op = make(Dev::Snap(snapshot(dev), latch::Set::from([])), true);
        op.latch();
        let reads = if check_on() { draw_reads(&op) } else { None };
        record_time("queue", t0);
        push(Work::Op { op, call: (name, regs), reads });
    } else {
        let _d = DRAW.lock().unwrap();
        drain();
        run_op(&make(Dev::Live(dev), false), Some((name, regs)));
    }
    noop(c);
}

/// Puts the headers of an operation in the table, on `gpu-exec` only: the synchronous path reads guest memory.
fn apply_latched(set: &latch::Set) {
    if ITEM_FRAME.get().is_some() {
        latch::apply(set);
    }
}

fn run_work(frame: u64, work: Work) {
    let run = |op: &Op, reads: Option<&Vec<Read>>, direct: Option<Direct>| {
        if let Dev::Snap(_, set) = op.dev() {
            apply_latched(set);
        }
        if let Some(reads) = reads {
            check(op, reads, direct.is_some());
        }
        run_op(op, direct);
    };
    match work {
        Work::Op { op, call, reads } => run(&op, reads.as_ref(), Some(call)),
        Work::Submit { list, reads } => {
            let t0 = std::time::Instant::now();
            for (i, op) in list.iter().flat_map(|b| b.ops.iter()).enumerate() {
                CB_REPLAYED.fetch_add(1, Ordering::Relaxed);
                run(op, reads.as_ref().and_then(|r| r[i].as_ref()), None);
            }
            record_time("replay", t0);
        }
        Work::Present { front, headers } => {
            apply_latched(&headers);
            // As the guest counts it once `Swap` is in.
            if ITEM_FRAME.get().is_some() {
                ITEM_FRAME.set(Some(frame + 1));
            }
            exec_present(frame, front);
        }
        Work::CreateShader { obj, container } => exec_create_shader(obj, container),
        Work::CreateDecl { obj, elems } => with_state(|s| s.create_decl(obj, elems)),
    }
}

/// The command processor's side of the ordering (`kernel::pm4`): the number of the last operation queued.
pub fn gpu_sample() -> u64 {
    QUEUE.get().map_or(0, Queue::enqueued)
}

/// Waits at most `timeout` until every operation up to `seq` ([`gpu_sample`]) is done; whether it is.
pub fn gpu_wait(seq: u64, timeout: std::time::Duration) -> bool {
    let Some(q) = QUEUE.get() else { return true };
    let (done, waited) = q.wait_timeout(seq, timeout);
    count_wait(&CP_WAIT, waited);
    done
}

// `WN_GPU_THREAD_CHECK=1`: the guest memory a draw reads (its indices and the vertices they reach) is hashed at the
// call (at the submit for a replayed one) and again when it executes. A difference means the guest reused memory
// without waiting for a fence held back.

/// (draws checked, draws that differ) since the start.
type Check = [AtomicU64; 2];
static CHECK_DIRECT: Check = [AtomicU64::new(0), AtomicU64::new(0)];
static CHECK_REPLAY: Check = [AtomicU64::new(0), AtomicU64::new(0)];
/// Differences written out one by one.
static CHECK_SHOWN: AtomicU64 = AtomicU64::new(0);
/// Differences by what differs first (indices, a stream of vertex attributes, a stream the shader indexes with a
/// computed register), then those whose buffer the guest locked since the call, to rewrite it or to append to it.
static CHECK_WHAT: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// With the check: per buffer, the locks that may rewrite it and those that only append; and the calls by their flags.
static LOCKS: Mutex<Option<std::collections::HashMap<u32, [u32; 2]>>> = Mutex::new(None);
static LOCK_FLAGS: Mutex<std::collections::BTreeMap<u32, u64>> = Mutex::new(std::collections::BTreeMap::new());

fn locks_of(obj: u32) -> [u32; 2] {
    LOCKS.lock().unwrap().as_ref().and_then(|m| m.get(&obj).copied()).unwrap_or_default()
}

/// `D3DLOCK_READONLY` and `D3DLOCK_NOOVERWRITE`: the caller promises not to change what the GPU may still read.
const LOCK_KEEPS_DATA: u32 = 0x10 | 0x1000;

/// Buffer object to the number of the last queued item that reads it.
static PENDING: std::sync::LazyLock<Mutex<std::collections::HashMap<u32, u64>>> = std::sync::LazyLock::new(Default::default);
/// Locks that waited for `gpu-exec` and the nanoseconds they waited, since the last report.
static LOCK_WAITS: AtomicU64 = AtomicU64::new(0);
static LOCK_WAIT: AtomicU64 = AtomicU64::new(0);

/// Records that item `seq` reads the buffers of `ops`.
fn note_pending<'a>(seq: u64, ops: impl Iterator<Item = &'a Op>) {
    let mut pending = PENDING.lock().unwrap();
    let mut last: Option<&latch::Set> = None;
    for op in ops {
        let Dev::Snap(_, set) = op.dev() else { continue };
        if last.is_some_and(|l| std::sync::Arc::ptr_eq(l, set)) {
            continue;
        }
        last = Some(set);
        for h in set.iter().filter(|h| h.kind == latch::Kind::Buffer) {
            pending.insert(h.obj, seq);
        }
    }
}

/// `VertexBuffer_Lock` / `IndexBuffer_Lock(buffer, offset, size, flags)`. On the console, D3D waits here while the GPU
/// still reads the buffer, unless the flags promise to keep its data. Nothing marks a resource busy for a native draw,
/// so the wait for the queued ones is here. Returns false: the guest body runs.
pub fn lock_buffer(c: &mut PPCContext) -> bool {
    let (obj, flags) = (u(c.r[3]), u(c.r[6]));
    let rewrites = flags & LOCK_KEEPS_DATA == 0;
    if check_on() {
        LOCKS.lock().unwrap().get_or_insert_default().entry(obj).or_default()[usize::from(!rewrites)] += 1;
        *LOCK_FLAGS.lock().unwrap().entry(flags).or_insert(0) += 1;
    }
    if rewrites {
        let seq = PENDING.lock().unwrap().get(&obj).copied();
        if let (Some(seq), Some(q)) = (seq, QUEUE.get()) {
            if q.completed() < seq {
                LOCK_WAITS.fetch_add(1, Ordering::Relaxed);
                count_wait(&LOCK_WAIT, q.wait(seq));
            }
        }
    }
    false
}

fn check_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WN_GPU_THREAD_CHECK").is_some())
}

/// What a draw reads from one buffer.
struct Read {
    /// The vertex stream, none for the indices.
    stream: Option<u32>,
    address: u32,
    size: u32,
    stride: u32,
    hash: u64,
    /// The buffer object, and how many times it was locked by then ([`LOCKS`]).
    buffer: u32,
    locks: [u32; 2],
}

/// Compares what `op` reads now with what it read at the call, for the index range and the streams its vertex
/// declaration names (other stream slots may hold leftovers).
fn check(op: &Op, at_call: &[Read], direct: bool) {
    let Some(now) = draw_reads(op) else { return };
    let counts = if direct { &CHECK_DIRECT } else { &CHECK_REPLAY };
    counts[0].fetch_add(1, Ordering::Relaxed);
    let Op::Draw { dev: Dev::Snap(snap, _), .. } = op else { return };
    // The streams the declaration names, and among them those the vertex shader indexes with a computed register.
    let (used, computed): (Option<Vec<u32>>, Vec<u32>) = {
        let l = layout::current();
        let st = STATE.lock().unwrap();
        let elements = st.as_ref().and_then(|s| s.elements(snap_word(snap, l.vertex_decl)));
        let shader = st.as_ref().map_or(0, |s| s.container_of(snap_word(snap, l.vertex_shader)));
        let computed = GPU.lock().unwrap().as_ref().and_then(|g| g.shader(shader)).zip(elements).map(|(sh, e)| draw::computed_streams(&sh.meta.vertex_attrs, e));
        (elements.map(|e| e.iter().map(|e| u32::from(e.stream)).collect()), computed.unwrap_or_default())
    };
    let used = |s: Option<u32>| s.is_none_or(|s| used.as_ref().is_none_or(|u| u.contains(&s)));
    let class = |r: &Read| r.stream.map_or(0, |s| if computed.contains(&s) { 2 } else { 1 });
    let differs = at_call.iter().filter(|a| used(a.stream) && !now.iter().any(|b| b.stream == a.stream && b.hash == a.hash)).min_by_key(|a| class(a));
    let Some(a) = differs else { return };
    counts[1].fetch_add(1, Ordering::Relaxed);
    CHECK_WHAT[class(a)].fetch_add(1, Ordering::Relaxed);
    let locks = locks_of(a.buffer);
    let locked = if locks[0] != a.locks[0] {
        CHECK_WHAT[3].fetch_add(1, Ordering::Relaxed);
        "to rewrite"
    } else if locks[1] != a.locks[1] {
        CHECK_WHAT[4].fetch_add(1, Ordering::Relaxed);
        "to append"
    } else {
        "no"
    };
    if frame() >= check_from() && CHECK_SHOWN.fetch_add(1, Ordering::Relaxed) < 20 {
        let what = a.stream.map_or_else(|| "index".into(), |s| format!("stream {s}{}", if computed.contains(&s) { " (computed fetch)" } else { "" }));
        eprintln!("[gputc] f{} {} {what} address {:#x} size {} stride {} buffer {:#x} locked since the call: {locked}", frame(), if direct { "direct" } else { "replayed" }, a.address, a.size, a.stride, a.buffer);
    }
}

/// The first frame whose differences are written out: the value of `WN_GPU_THREAD_CHECK`.
fn check_from() -> u64 {
    static N: OnceLock<u64> = OnceLock::new();
    *N.get_or_init(|| std::env::var("WN_GPU_THREAD_CHECK").ok().and_then(|v| v.parse().ok()).unwrap_or(0))
}

/// The reads of a draw from buffers (none for the other operations), with the headers it latched. Everything is read so
/// that a stale binding cannot fault.
fn draw_reads(op: &Op) -> Option<Vec<Read>> {
    use std::hash::{Hash, Hasher};
    /// Bytes read from one buffer, at most.
    const BYTES: u32 = 0x40_0000;
    let Op::Draw { src, dev: Dev::Snap(snap, set), .. } = op else { return None };
    let l = layout::current();
    let word = |o: u32| snap_word(snap, o);
    let buffer = |obj: u32| set.iter().find(|h| h.obj == obj && h.kind == latch::Kind::Buffer).map(|h| (decode::VertexBufferFetch::decode(h.words[0], h.words[1]), h.words[1]));
    let mut reads = Vec::new();
    let mut read = |stream, buffer: u32, address: u32, size: u32, stride: u32, chunks: &mut dyn Iterator<Item = u32>| {
        let bytes = mem::try_read_bytes(address, size as usize);
        let mut h = std::hash::DefaultHasher::new();
        match &bytes {
            Some(b) => chunks.for_each(|at| b.get(at as usize..(at + stride).min(size) as usize).hash(&mut h)),
            None => 0u8.hash(&mut h),
        }
        reads.push(Read { stream, address, size, stride, hash: h.finish(), buffer, locks: locks_of(buffer) });
    };
    // The vertices the draw reaches, ascending.
    let vertices: Vec<u32> = match *src {
        Source::Streams { start, count } => (start..start.saturating_add(count.min(0x10_0000))).collect(),
        Source::Indexed { start_index, base_vertex, count } => {
            let obj = l.index_buffer.map(word).filter(|&o| o != 0)?;
            let (ib, _) = buffer(obj)?;
            let address = ib.address.wrapping_add(2 * start_index);
            let size = count.saturating_mul(2).min(BYTES);
            read(None, obj, address, size, size.max(1), &mut std::iter::once(0));
            let bytes = mem::try_read_bytes(address, size as usize)?;
            let mut v: Vec<u32> = bytes.as_chunks::<2>().0.iter().map(|&c| u16::from_be_bytes(c)).filter(|&i| i != 0xFFFF).filter_map(|i| u32::try_from(i64::from(i) + i64::from(base_vertex)).ok()).collect();
            v.sort_unstable();
            v.dedup();
            v
        }
        Source::UserData { .. } => return None,
    };
    let (Some(&lo), Some(&hi)) = (vertices.first(), vertices.last()) else { return Some(reads) };
    for i in 0..16u32 {
        let vb = word(l.stream_vb + l.stream_vb_step * i);
        let stride = 4 * u32::from(snap[(l.stream_stride + i) as usize]);
        if vb == 0 || stride == 0 {
            continue;
        }
        let Some((f, raw_size)) = buffer(vb) else { continue };
        let offset = match l.stream_offset {
            StreamOffset::At(o) => word(o + 8 * i),
            StreamOffset::Remaining(o) => raw_size.saturating_sub(word(o - 8 * i)),
        };
        let clamp = |v: u64| v.min(u64::from(f.size)) as u32;
        let from = clamp(u64::from(offset) + u64::from(lo) * u64::from(stride));
        let size = (clamp(u64::from(offset) + (u64::from(hi) + 1) * u64::from(stride)) - from).min(BYTES);
        read(Some(i), vb, f.address.wrapping_add(from), size, stride, &mut vertices.iter().map(|&v| (v - lo).saturating_mul(stride)).take_while(|&at| at < size));
    }
    Some(reads)
}

/// The GPU thread's lines of the `WN_FPS_LOG` report.
fn thread_report() {
    let Some(q) = QUEUE.get() else { return };
    let secs = |c: &AtomicU64| c.swap(0, Ordering::Relaxed) as f64 * 1e-9;
    let (locks, lock_wait) = (LOCK_WAITS.swap(0, Ordering::Relaxed), secs(&LOCK_WAIT));
    eprintln!("[fps]   gpu thread: guest waited {:.2}s, gpu-cp waited {:.2}s, gpu-exec idle {:.2}s, {locks} buffer locks waited {lock_wait:.2}s", secs(&GUEST_WAIT), secs(&CP_WAIT), q.take_idle().as_secs_f64());
    if check_on() {
        let c = |k: &Check| (k[0].load(Ordering::Relaxed), k[1].load(Ordering::Relaxed));
        let ((d, dd), (r, rd)) = (c(&CHECK_DIRECT), c(&CHECK_REPLAY));
        let w: [u64; 5] = std::array::from_fn(|i| CHECK_WHAT[i].load(Ordering::Relaxed));
        eprintln!("[fps]   gpu thread check: direct {d} draws, {dd} differ; replayed {r} draws, {rd} differ; first difference: indices {}, vertices {}, computed fetch {}; buffer locked since the call to rewrite {}, to append {}; locks by flags {:x?}", w[0], w[1], w[2], w[3], w[4], LOCK_FLAGS.lock().unwrap());
    }
}

/// `DrawVerticesUP(dev, prim, vertexCount, pData, stride)`.
pub fn draw_vertices_up(c: &mut PPCContext) {
    let (prim, count, data, stride) = (u(c.r[4]), u(c.r[5]), u(c.r[6]), u(c.r[7]));
    draw_call("DrawVerticesUP", c, prim, Source::UserData { count, data, stride });
}

/// `BeginVertices(dev, prim, vertexCount, stride)` returns a write pointer. The guest body reserves room in the
/// command ring and writes the vertices inline in its PM4; nothing here reads the ring, so the vertices go to a
/// scratch buffer (one per device: contexts record from several threads) and `EndVertices` draws them (XUI draws
/// all its text this way).
pub fn begin_vertices(c: &mut PPCContext) {
    const SCRATCH_SIZE: u32 = 0x10_0000;
    let (dev, prim, count, stride) = (u(c.r[3]), u(c.r[4]), u(c.r[5]), u(c.r[6]));
    let mut p = PENDING_BEGIN.lock().unwrap();
    let buf = *p.scratch.entry(dev).or_insert_with(|| mem::sys_alloc(SCRATCH_SIZE, 0x1000));
    if count.saturating_mul(stride) > SCRATCH_SIZE {
        eprintln!("[gpu] BeginVertices: {count} vertices of {stride} bytes do not fit the scratch buffer");
    }
    p.pending.insert(dev, (prim, count, stride, buf));
    c.r[3] = u64::from(buf);
}

/// `EndVertices(dev)`: draws what `BeginVertices` handed out.
pub fn end_vertices(c: &mut PPCContext) {
    let Some((prim, count, stride, buf)) = PENDING_BEGIN.lock().unwrap().pending.remove(&u(c.r[3])) else { return };
    draw_call("EndVertices", c, prim, Source::UserData { count, data: buf, stride });
}

#[derive(Default)]
struct Pending {
    /// Per device: the draw `BeginVertices` announced (primitive, vertex count, stride, scratch buffer).
    pending: std::collections::HashMap<u32, (u32, u32, u32, u32)>,
    scratch: std::collections::HashMap<u32, u32>,
}
static PENDING_BEGIN: std::sync::LazyLock<Mutex<Pending>> = std::sync::LazyLock::new(|| Mutex::new(Pending::default()));

/// `DrawVertices(dev, prim, startVertex, vertexCount)`.
pub fn draw_vertices(c: &mut PPCContext) {
    let (prim, start, count) = (u(c.r[4]), u(c.r[5]), u(c.r[6]));
    draw_call("DrawVertices", c, prim, Source::Streams { start, count });
}

/// `DrawIndexedVertices(dev, prim, baseVertex, startIndex, indexCount)`: ribbons draw slices of one index
/// buffer (`r6` = first index, `r7` = count, they add up to the buffer's length).
pub fn draw_indexed_vertices(c: &mut PPCContext) {
    let (prim, base_vertex, start_index, count) = (u(c.r[4]), u(c.r[5]) as i32, u(c.r[6]), u(c.r[7]));
    draw_call("DrawIndexedVertices", c, prim, Source::Indexed { start_index, base_vertex, count });
}

pub fn report() -> String {
    drain();
    if let Some(m) = DRAW_COUNTS.lock().unwrap().as_ref() {
        for (k, n) in m {
            eprintln!("[gpu] draws {k}: {n}");
        }
    }
    if cb_log() || CB_BEGUN.load(Ordering::Relaxed) > 0 {
        eprintln!(
            "[cb] {} buffers begun, {} runs, {} submits ({} without a run), {} operations recorded, {} replayed",
            CB_BEGUN.load(Ordering::Relaxed),
            CB_RUNS.load(Ordering::Relaxed),
            CB_SUBMITS.load(Ordering::Relaxed),
            CB_TIMEOUTS.load(Ordering::Relaxed),
            CB_RECORDED.load(Ordering::Relaxed),
            CB_REPLAYED.load(Ordering::Relaxed)
        );
    }
    format!(
        "[gpu] {} frames presented, {} fence mailbox updates",
        FRAMES.load(Ordering::Relaxed),
        FENCE_UPDATES.load(Ordering::Relaxed)
    )
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn the_constant_blocks_and_the_rest_make_up_the_snapshot() {
        for l in [&crate::d3d17559::LAYOUT, &crate::d3d2135::LAYOUT] {
            let [a, b, c] = outside_constants(l);
            assert_eq!((a.start, a.end), (0, l.vs_constants as usize));
            assert_eq!((b.start, b.end), (a.end + draw::UBO_SIZE, l.ps_constants as usize));
            assert_eq!((c.start, c.end), (b.end + draw::UBO_SIZE, SNAPSHOT_SIZE as usize));
            assert!(b.start <= b.end && c.start <= c.end);
        }
    }
}
