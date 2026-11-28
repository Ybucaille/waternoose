//! `--trace-d3d`: wrappers on the Direct3D entry points the boot animation calls (step 5.2 of
//! `docs/bootanim.md`). Same mechanism as `probes`: executable-side `f_<addr>` definitions take over every
//! call and forward to the module's own body. Off by default (the wrappers then only forward).
//!
//! Output: per-entry call counts on stderr at exit, and a full log of the first frames (a frame is the
//! span between two calls of Swap, `0x980291F0`) in `cache/trace-d3d.log`. Pointer arguments are dumped
//! (first 56 bytes, guest endianness) in the log. Nothing of it belongs in the repository.

use crate::probes::MODULE;
use runtime::{mem, PPCContext};
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

pub static ENABLED: AtomicBool = AtomicBool::new(false);
static FRAME: AtomicU64 = AtomicU64::new(0);
static SEQ: AtomicU64 = AtomicU64::new(0);
static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);
static MAX_FRAMES: AtomicU64 = AtomicU64::new(3);
/// Extra frames to log in full (`--trace-frame N`).
static EXTRA: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// Device pointer (return value of CreateDevice), not dumped again and again.
static DEVICE: AtomicU64 = AtomicU64::new(0);
/// Calls made from the animation code (`0x9800E000..0x98020EF0`) are the ones traced and counted.
const ANIM: std::ops::Range<u32> = 0x9800_E000..0x9802_0EF0;
static INTERNAL: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
/// Entry points that return a new object.
const CREATORS: [u32; 8] = [
    0x9802_7F38,
    0x9802_68E0,
    0x9802_6A00,
    0x9802_68C0,
    0x9802_E738,
    0x9802_E810,
    0x9802_7C70,
    0x9802_8120,
];
const SWAP: u32 = 0x9802_91F0;

macro_rules! entries {
    ($($f:ident $addr:literal $name:literal $api:literal;)*) => {
        const NAMES: &[(u32, &str)] = &[$(($addr, $api)),*];
        static COUNTS: [AtomicU64; NAMES.len()] = [const { AtomicU64::new(0) }; NAMES.len()];
        $(
            /// Trace wrapper.
            ///
            /// # Safety
            /// Called by recompiled code with its live context.
            #[export_name = $name]
            pub unsafe extern "C" fn $f(c: *mut PPCContext) {
                static P: AtomicUsize = AtomicUsize::new(0);
                if !ENABLED.load(Ordering::Relaxed) {
                    unsafe { real($name, &P)(c) };
                    return;
                }
                unsafe { traced(c, $addr, &P, $name) };
            }
        )*
    };
}

fn real(name: &str, cache: &AtomicUsize) -> unsafe extern "C" fn(*mut PPCContext) {
    let mut p = cache.load(Ordering::Relaxed);
    if p == 0 {
        let n = std::ffi::CString::new(name).unwrap();
        // SAFETY: handle returned by dlopen.
        p = unsafe {
            libc::dlsym(
                MODULE.load(Ordering::Relaxed) as *mut libc::c_void,
                n.as_ptr(),
            )
        } as usize;
        assert!(p != 0, "trace target {name:?} not found");
        cache.store(p, Ordering::Relaxed);
    }
    // SAFETY: the symbol is a recompiled function with the PPCFunc ABI.
    unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(*mut PPCContext)>(p) }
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

fn name_of(addr: u32) -> &'static str {
    NAMES.iter().find(|e| e.0 == addr).map_or("?", |e| e.1)
}

thread_local! { static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }

unsafe fn traced(c: *mut PPCContext, addr: u32, cache: &AtomicUsize, name: &str) {
    let idx = NAMES.iter().position(|e| e.0 == addr).unwrap();
    // SAFETY: caller passes a live context.
    if !ANIM.contains(&(unsafe { (*c).lr } as u32)) {
        INTERNAL[idx].fetch_add(1, Ordering::Relaxed);
        unsafe { real(name, cache)(c) };
        return;
    }
    COUNTS[idx].fetch_add(1, Ordering::Relaxed);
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
            name_of(addr),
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
    unsafe { real(name, cache)(c) };
    DEPTH.with(|d| d.set(depth));
    if addr == 0x9802_1960 {
        // SAFETY: as above.
        DEVICE.store(unsafe { (*c).r[3] }, Ordering::Relaxed);
    }
    if logging {
        let x = unsafe { &*c };
        let mut s = format!(
            "F{frame} #{seq} t{tid} {:w$}{addr:08X} ret r3={:x} f1={}",
            "",
            x.r[3] as u32,
            x.f[1],
            w = depth as usize * 2
        );
        // Creators return a resource header or a shader object: dump it.
        if CREATORS.contains(&addr) {
            if let Some(d) = dump(x.r[3] as u32) {
                let _ = write!(s, "\n    [ret] {d}");
            }
        }
        emit(&s);
    }
    if addr == SWAP {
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
    let mut s = format!("d3d trace: {} frames swapped; calls per entry point (from the animation / from D3D itself):\n", FRAME.load(Ordering::Relaxed));
    for (i, (a, n)) in NAMES.iter().enumerate() {
        let _ = writeln!(
            s,
            "  {a:08X} {n} {} {}",
            COUNTS[i].load(Ordering::Relaxed),
            INTERNAL[i].load(Ordering::Relaxed)
        );
    }
    s
}

entries! {
    e00 0x98021558 "f_98021558" "D3DDevice_Release";
    e01 0x980215E0 "f_980215E0" "D3DDevice_AcquireThreadOwnership";
    e02 0x98021620 "f_98021620" "D3DDevice_ReleaseThreadOwnership";
    e03 0x98021630 "f_98021630" "D3DDevice_UnbindAll";
    e04 0x98021960 "f_98021960" "Direct3D_CreateDevice";
    e05 0x98021D20 "f_98021D20" "SetRenderState_CullMode";
    e06 0x98021D80 "f_98021D80" "SetRenderState_AlphaTestEnable";
    e07 0x98021DB8 "f_98021DB8" "SetRenderState_AlphaBlendEnable";
    e08 0x98021ED8 "f_98021ED8" "SetRenderState_SrcBlend";
    e09 0x98021F68 "f_98021F68" "SetRenderState_DestBlend";
    e10 0x980221E0 "f_980221E0" "SetRenderState_AlphaRef";
    e11 0x98022240 "f_98022240" "SetRenderState_AlphaFunc";
    e12 0x98022448 "f_98022448" "SetRenderState_ZEnable";
    e13 0x98022488 "f_98022488" "SetRenderState_ZWriteEnable";
    e14 0x980224B8 "f_980224B8" "SetRenderState_ZFunc";
    e15 0x980229E8 "f_980229E8" "SetRenderState_ColorWriteEnable";
    e16 0x980235C0 "f_980235C0" "SetSamplerState_MinFilter";
    e17 0x98023768 "f_98023768" "SetSamplerState_MagFilter";
    e18 0x980240E0 "f_980240E0" "SetStreamSource";
    e19 0x98024200 "f_98024200" "SetIndices";
    e20 0x98024290 "f_98024290" "GetRenderTarget";
    e21 0x980242D8 "f_980242D8" "GetDepthStencilSurface";
    e22 0x98024CD8 "f_98024CD8" "SetDepthStencilSurface";
    e23 0x98024FB0 "f_98024FB0" "SetRenderTarget";
    e24 0x980250F0 "f_980250F0" "Texture_Unlock";
    e25 0x980268A8 "f_980268A8" "BaseTexture_GetLevelCount";
    e26 0x980268B8 "f_980268B8" "BaseTexture_GetTailBaseLevel";
    e27 0x980268C0 "f_980268C0" "Texture_GetLevelAddress";
    e28 0x980268E0 "f_980268E0" "CreateTexture";
    e29 0x98026A00 "f_98026A00" "CreateRenderTarget";
    e30 0x98026B38 "f_98026B38" "SetTexture";
    e31 0x98027560 "f_98027560" "SetVertexShaderConstantF";
    e32 0x98027638 "f_98027638" "SetPixelShaderConstantF";
    e33 0x98027748 "f_98027748" "SetPixelShader";
    e34 0x98027950 "f_98027950" "SetVertexShader";
    e35 0x98027B68 "f_98027B68" "SetVertexDeclaration";
    e36 0x98027C70 "f_98027C70" "CreateVertexDeclaration";
    e37 0x98027F38 "f_98027F38" "CreatePixelShader";
    e38 0x98028120 "f_98028120" "CreateVertexShader";
    e39 0x980291E8 "f_980291E8" "Device_SyncPresent";
    e40 0x980291F0 "f_980291F0" "Swap";
    e41 0x98029958 "f_98029958" "Device_FinishFrame";
    e42 0x9802ACE8 "f_9802ACE8" "Clear";
    e43 0x9802B038 "f_9802B038" "BeginTiling";
    e44 0x9802B3A8 "f_9802B3A8" "EndTiling";
    e45 0x9802BD30 "f_9802BD30" "DrawVerticesUP";
    e46 0x9802BD78 "f_9802BD78" "DrawVertices";
    e47 0x9802C190 "f_9802C190" "DrawIndexedVertices";
    e48 0x9802E190 "f_9802E190" "Resolve";
    e49 0x9802E1E0 "f_9802E1E0" "PersistDisplay";
    e50 0x9802E738 "f_9802E738" "CreateVertexBuffer";
    e51 0x9802E800 "f_9802E800" "VertexBuffer_Unlock";
    e52 0x9802E810 "f_9802E810" "CreateIndexBuffer";
    e53 0x9802E8C0 "f_9802E8C0" "IndexBuffer_Unlock";
    e54 0x9802F3B8 "f_9802F3B8" "Resource_Release";
    e55 0x9802F918 "f_9802F918" "VertexBuffer_Lock";
    e56 0x9802F968 "f_9802F968" "IndexBuffer_Lock";
}
