//! Native audio for recompiled modules (step 5.5 of `docs/bootanim.md`, section 5): XMA1 decoding with the
//! system FFmpeg (`xma1` decoder, dynamically linked through a small C shim) and playback through the
//! PulseAudio client API, which PipeWire serves (`pipewire-pulse`). The pulse library is loaded at run time:
//! with no sound server (or `mute`) playback is paced by the wall clock instead, so a missing audio device
//! never fails anything and `wait` keeps its meaning.

pub mod out;

use std::ffi::{c_char, c_int, c_void, CString};
use std::io::Write;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

extern "C" {
    fn wn_xma_decode(data: *const u8, len: usize, out: *mut *mut i16, frames: *mut usize, rate: *mut c_int, channels: *mut c_int) -> c_int;
    fn wn_xma_free(p: *mut i16);
}

extern "C" {
    fn wn_xma2_open(channels: c_int, rate: c_int) -> *mut c_void;
    fn wn_xma2_packet(h: *mut c_void, data: *const u8, len: c_int, out: *mut i16, cap: c_int) -> c_int;
    fn wn_xma2_flush(h: *mut c_void);
    fn wn_xma2_close(h: *mut c_void);
}

/// Decoder of one XMA2 stream fed packet by packet (the console's hardware contexts: 2048-byte packets).
pub struct Xma2Decoder {
    h: *mut c_void,
    channels: usize,
}

// SAFETY: the decoder is used from one thread at a time (it is moved, never shared).
unsafe impl Send for Xma2Decoder {}

impl Xma2Decoder {
    pub fn new(channels: u32, rate: u32) -> Option<Xma2Decoder> {
        // SAFETY: plain constructor; null on failure.
        let h = unsafe { wn_xma2_open(channels as c_int, rate as c_int) };
        (!h.is_null()).then_some(Xma2Decoder { h, channels: channels as usize })
    }

    /// Decodes one packet; returns interleaved samples (possibly none while a frame spans packets).
    pub fn decode_packet(&mut self, packet: &[u8]) -> Vec<i16> {
        // A packet holds up to 63 frames of 512 samples per channel: a smaller buffer drops decoded frames.
        let mut out = vec![0i16; 32768 * self.channels];
        // SAFETY: valid buffers for the duration of the call.
        let n = unsafe { wn_xma2_packet(self.h, packet.as_ptr(), packet.len() as c_int, out.as_mut_ptr(), out.len() as c_int) };
        out.truncate(n.max(0) as usize * self.channels);
        out
    }

    pub fn flush(&mut self) {
        // SAFETY: live decoder.
        unsafe { wn_xma2_flush(self.h) };
    }
}

impl Drop for Xma2Decoder {
    fn drop(&mut self) {
        // SAFETY: freed once.
        unsafe { wn_xma2_close(self.h) };
    }
}

/// Decoded audio: interleaved signed 16-bit samples.
#[derive(Debug, Clone)]
pub struct Pcm {
    pub rate: u32,
    pub channels: u32,
    pub samples: Vec<i16>,
}

impl Pcm {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1) as usize
    }

    pub fn seconds(&self) -> f64 {
        self.frames() as f64 / f64::from(self.rate.max(1))
    }

    /// Index (in frames) of the first sample whose magnitude exceeds `threshold`.
    pub fn onset(&self, threshold: i16) -> Option<usize> {
        let ch = self.channels.max(1) as usize;
        self.samples.chunks(ch).position(|f| f.iter().any(|s| s.unsigned_abs() > threshold.unsigned_abs()))
    }

    /// Writes a canonical 16-bit PCM WAV file.
    pub fn write_wav(&self, path: &str) -> std::io::Result<()> {
        let data_len = (self.samples.len() * 2) as u32;
        let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
        f.write_all(b"RIFF")?;
        f.write_all(&(36 + data_len).to_le_bytes())?;
        f.write_all(b"WAVEfmt ")?;
        f.write_all(&16u32.to_le_bytes())?;
        f.write_all(&1u16.to_le_bytes())?;
        f.write_all(&(self.channels as u16).to_le_bytes())?;
        f.write_all(&self.rate.to_le_bytes())?;
        f.write_all(&(self.rate * self.channels * 2).to_le_bytes())?;
        f.write_all(&((self.channels * 2) as u16).to_le_bytes())?;
        f.write_all(&16u16.to_le_bytes())?;
        f.write_all(b"data")?;
        f.write_all(&data_len.to_le_bytes())?;
        for s in &self.samples {
            f.write_all(&s.to_le_bytes())?;
        }
        f.flush()
    }
}

/// Decodes a RIFF/WAVE file whose payload is XMA1 (format `0x165`) to PCM.
pub fn decode_xma1(riff: &[u8]) -> Result<Pcm, String> {
    let (mut out, mut frames, mut rate, mut channels) = (std::ptr::null_mut(), 0usize, 0, 0);
    // SAFETY: the shim reads `riff` only during the call and returns a malloc()ed buffer of
    // `frames * channels` samples that we copy and free.
    let r = unsafe { wn_xma_decode(riff.as_ptr(), riff.len(), &mut out, &mut frames, &mut rate, &mut channels) };
    if r != 0 || out.is_null() {
        return Err("FFmpeg could not decode the XMA1 stream".into());
    }
    // SAFETY: see above.
    let samples = unsafe { std::slice::from_raw_parts(out, frames * channels as usize).to_vec() };
    // SAFETY: allocated by the shim.
    unsafe { wn_xma_free(out) };
    Ok(Pcm { rate: rate as u32, channels: channels as u32, samples })
}

// ---- playback

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type NewFn = unsafe extern "C" fn(*const c_char, *const c_char, c_int, *const c_char, *const c_char, *const SampleSpec, *const c_void, *const BufferAttr, *mut c_int) -> *mut c_void;
type WriteFn = unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int;
type DrainFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type FreeFn = unsafe extern "C" fn(*mut c_void);
type LatencyFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> u64;

struct Pulse {
    new: NewFn,
    write: WriteFn,
    drain: DrainFn,
    free: FreeFn,
    latency: LatencyFn,
}

fn pulse() -> Option<&'static Pulse> {
    static P: OnceLock<Option<Pulse>> = OnceLock::new();
    P.get_or_init(|| {
        // SAFETY: plain dlopen/dlsym of the documented simple API; the signatures are those of
        // `<pulse/simple.h>`.
        unsafe {
            let h = libc::dlopen(c"libpulse-simple.so.0".as_ptr(), libc::RTLD_NOW);
            if h.is_null() {
                return None;
            }
            let sym = |n: &std::ffi::CStr| libc::dlsym(h, n.as_ptr());
            let (a, b, c, d, e) = (sym(c"pa_simple_new"), sym(c"pa_simple_write"), sym(c"pa_simple_drain"), sym(c"pa_simple_free"), sym(c"pa_simple_get_latency"));
            if [a, b, c, d, e].iter().any(|p| p.is_null()) {
                return None;
            }
            Some(Pulse {
                new: std::mem::transmute::<*mut c_void, NewFn>(a),
                write: std::mem::transmute::<*mut c_void, WriteFn>(b),
                drain: std::mem::transmute::<*mut c_void, DrainFn>(c),
                free: std::mem::transmute::<*mut c_void, FreeFn>(d),
                latency: std::mem::transmute::<*mut c_void, LatencyFn>(e),
            })
        }
    })
    .as_ref()
}

#[derive(Default)]
struct State {
    /// Incremented by every `play`; a playback thread of an older generation stops.
    generation: u64,
    /// The current playback has finished (or never started).
    finished: bool,
}

static STATE: Mutex<State> = Mutex::new(State { generation: 0, finished: true });
static DONE: Condvar = Condvar::new();

/// Starts playing `pcm` from the beginning, replacing any playback in progress. Returns at once.
/// With `mute` (or no usable sound server) nothing is heard but `wait` still takes the sound's duration.
pub fn play(pcm: std::sync::Arc<Pcm>, mute: bool) {
    let gen = {
        let mut s = STATE.lock().unwrap();
        s.generation += 1;
        s.finished = false;
        s.generation
    };
    let spawned = std::thread::Builder::new().name("audio-out".into()).spawn(move || {
        run(&pcm, mute, gen);
        let mut s = STATE.lock().unwrap();
        if s.generation == gen {
            s.finished = true;
        }
        DONE.notify_all();
    });
    if spawned.is_err() {
        STATE.lock().unwrap().finished = true;
    }
}

/// Blocks until the current playback has finished (returns at once when there is none).
pub fn wait() {
    let mut s = STATE.lock().unwrap();
    let gen = s.generation;
    while !s.finished && s.generation == gen {
        s = DONE.wait(s).unwrap();
    }
}

fn run(pcm: &Pcm, mute: bool, gen: u64) {
    let current = || STATE.lock().unwrap().generation == gen;
    let chunk_frames = (pcm.rate as usize / 50).max(1); // 20 ms
    let ch = pcm.channels as usize;
    let mut stream: *mut c_void = std::ptr::null_mut();
    let api = if mute { None } else { pulse() };
    if let Some(p) = api {
        let spec = SampleSpec { format: 3 /* PA_SAMPLE_S16LE */, rate: pcm.rate, channels: pcm.channels as u8 };
        let bytes_per_s = pcm.rate * pcm.channels * 2;
        let attr = BufferAttr { maxlength: u32::MAX, tlength: bytes_per_s / 10, prebuf: u32::MAX, minreq: u32::MAX, fragsize: u32::MAX };
        let (name, sname) = (CString::new("waternoose").unwrap(), CString::new("boot sound").unwrap());
        let mut err = 0;
        // SAFETY: valid pointers for the duration of the call; PA_STREAM_PLAYBACK is 1.
        stream = unsafe { (p.new)(std::ptr::null(), name.as_ptr(), 1, std::ptr::null(), sname.as_ptr(), &spec, std::ptr::null(), &attr, &mut err) };
        if stream.is_null() {
            eprintln!("[audio] no sound server (pulse error {err}); playing silently");
        } else {
            // SAFETY: live stream.
            let lat = unsafe { (p.latency)(stream, &mut err) };
            eprintln!("[audio] playing {:.2} s through PulseAudio/PipeWire (latency {:.0} ms)", pcm.seconds(), lat as f64 / 1000.0);
        }
    } else if !mute {
        eprintln!("[audio] libpulse-simple not found; playing silently");
    }
    let t0 = Instant::now();
    let mut sent = 0usize;
    while sent < pcm.frames() && current() {
        let n = chunk_frames.min(pcm.frames() - sent);
        let slice = &pcm.samples[sent * ch..(sent + n) * ch];
        match api {
            Some(p) if !stream.is_null() => {
                let mut err = 0;
                // SAFETY: live stream, valid sample slice.
                if unsafe { (p.write)(stream, slice.as_ptr().cast(), slice.len() * 2, &mut err) } < 0 {
                    eprintln!("[audio] write error {err}");
                    break;
                }
            }
            _ => {
                // Silent pacing: stay at the sample clock.
                let due = Duration::from_secs_f64((sent + n) as f64 / f64::from(pcm.rate));
                if let Some(d) = due.checked_sub(t0.elapsed()) {
                    std::thread::sleep(d);
                }
            }
        }
        sent += n;
    }
    if let Some(p) = api {
        if !stream.is_null() {
            let mut err = 0;
            // SAFETY: live stream, freed once.
            unsafe {
                if current() {
                    (p.drain)(stream, &mut err);
                }
                (p.free)(stream);
            }
            if current() {
                eprintln!("[audio] finished after {:.2} s of wall time", t0.elapsed().as_secs_f64());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_roundtrip_header() {
        let pcm = Pcm { rate: 48000, channels: 2, samples: vec![0, 0, 5, -5, 0, 0] };
        assert_eq!(pcm.frames(), 3);
        assert_eq!(pcm.onset(2), Some(1));
        let p = std::env::temp_dir().join(format!("wn-audio-{}.wav", std::process::id()));
        pcm.write_wav(p.to_str().unwrap()).unwrap();
        let b = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(&b[0..4], b"RIFF");
        assert_eq!(b.len(), 44 + 12);
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(decode_xma1(&[0u8; 64]).is_err());
    }

    #[test]
    fn silent_playback_finishes() {
        let pcm = std::sync::Arc::new(Pcm { rate: 48000, channels: 1, samples: vec![0; 4800] });
        play(pcm, true);
        wait();
        assert!(STATE.lock().unwrap().finished);
    }
}
