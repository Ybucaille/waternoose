//! Native replacement of the boot animation's audio functions (step 5.5 of `docs/bootanim.md`, section 5).
//! Same symbol interposition as `probes`. The animation's own functions (`this` = the sound object at
//! `0x980690E0`, always passed in `r3`):
//!
//! - `0x9800E448` `Setup(this)`: initialises the XAudio engine (`0x9804AA10`), fetches the `"audio"`
//!   resource with `XexGetModuleSection`, copies the XMA1 data to a heap buffer and fills `this`. Returns an
//!   HRESULT in `r3`: 0, `0x80004005` (resource error) or `0x8007000E` (no memory). Called once, from
//!   `Start`, before the main loop.
//! - `0x9800E550` `Play(this)`: (re)creates the XMA source and starts it from the beginning. Returns 0, or
//!   `0x80004005` when `Setup` did not run. Called once right after `Setup` (before the first `Update`,
//!   so at frame 0), and again when the timeline passes 10 s with the loop flag (`this[0x1A]`... of the
//!   scene) set.
//! - `0x9800E5F0` `Wait(this)`: when a source exists and is still playing, waits on an event until it
//!   ends; returns nothing. Called by `Update` just before the restart `Play` of the loop.
//!
//! None of the XAudio engine (`0x9804A000..`) is reached any more.

use audio::Pcm;
use runtime::{mem, PPCContext};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static MUTE: AtomicBool = AtomicBool::new(false);
static WAV: Mutex<Option<String>> = Mutex::new(None);
static PCM: OnceLock<Option<Arc<Pcm>>> = OnceLock::new();

/// `--mute` / `WN_MUTE=1` silences the output (the sound still takes its duration); `WN_AUDIO_WAV=<path>`
/// writes the decoded PCM there, `WN_AUDIO_RAW=<path>` the undecoded resource (a RIFF/WAVE file).
pub fn configure(mute: bool) {
    MUTE.store(mute || std::env::var_os("WN_MUTE").is_some_and(|v| v != "0"), Ordering::Relaxed);
    audio::out::set_mute(MUTE.load(Ordering::Relaxed));
    *WAV.lock().unwrap() = std::env::var("WN_AUDIO_WAV").ok().filter(|s| !s.is_empty());
}

fn decode() -> Option<Arc<Pcm>> {
    let (addr, size) = kernel::modules::find_section("audio")?;
    // SAFETY: the resource lies inside the mapped image.
    let riff = unsafe { std::slice::from_raw_parts(mem::ptr(addr).cast_const(), size as usize) };
    if let Ok(path) = std::env::var("WN_AUDIO_RAW") {
        let _ = std::fs::write(path, riff);
    }
    let t = std::time::Instant::now();
    match audio::decode_xma1(riff) {
        Ok(p) => {
            eprintln!(
                "[audio] decoded {size} bytes of XMA1 to {:.3} s of {} Hz x{} PCM in {:.0} ms",
                p.seconds(),
                p.rate,
                p.channels,
                t.elapsed().as_secs_f64() * 1e3
            );
            if let Some(path) = WAV.lock().unwrap().as_deref() {
                match p.write_wav(path) {
                    Ok(()) => eprintln!("[audio] wrote {path}"),
                    Err(e) => eprintln!("[audio] {path}: {e}"),
                }
            }
            Some(Arc::new(p))
        }
        Err(e) => {
            eprintln!("[audio] {e}");
            None
        }
    }
}

/// `Setup(this)` `0x9800E448`.
///
/// # Safety
/// Called by recompiled code with its live context.
#[no_mangle]
pub unsafe extern "C" fn f_9800E448(c: *mut PPCContext) {
    let c = unsafe { &mut *c };
    let ok = PCM.get_or_init(decode).is_some();
    c.r[3] = if ok { 0 } else { 0x8000_4005 };
}

/// `Play(this)` `0x9800E550`.
///
/// # Safety
/// Called by recompiled code with its live context.
#[no_mangle]
pub unsafe extern "C" fn f_9800E550(c: *mut PPCContext) {
    let c = unsafe { &mut *c };
    match PCM.get().and_then(Option::as_ref) {
        Some(p) => {
            eprintln!(
                "[audio] play at frame {} ({} Update calls)",
                crate::probes::RENDER_CALLS.load(Ordering::Relaxed),
                crate::probes::UPDATE_CALLS.load(Ordering::Relaxed)
            );
            audio::play(p.clone(), MUTE.load(Ordering::Relaxed));
            c.r[3] = 0;
        }
        None => c.r[3] = 0x8000_4005,
    }
}

/// `Wait(this)` `0x9800E5F0`.
///
/// # Safety
/// Called by recompiled code with its live context.
#[no_mangle]
pub unsafe extern "C" fn f_9800E5F0(_c: *mut PPCContext) {
    audio::wait();
}
