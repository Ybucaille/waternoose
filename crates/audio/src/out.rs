//! Streaming output of the guest's XAudio render driver (step 6.6): 48 kHz stereo `f32` frames pushed by the
//! kernel, played through PulseAudio/PipeWire on a writer thread (so the guest's audio thread never blocks
//! on the sound server). With `mute`, or no sound server, frames are counted and dropped.
//!
//! Frames of the several render drivers are summed per period (`DriverMixer`).
//!
//! Environment: `WN_AUDIO_STATS=1` logs frames submitted and the peak level once per second;
//! `WN_XAUDIO_WAV=<path>` records the stream (16-bit stereo) to a WAV file, patched once per second.

use super::{pulse, BufferAttr, SampleSpec};
use std::ffi::{c_int, c_void, CString};
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const RATE: u32 = 48_000;

static MUTE: AtomicBool = AtomicBool::new(false);
static TX: OnceLock<Mutex<SyncSender<Vec<f32>>>> = OnceLock::new();

/// Silences the output (frames are still counted and recorded).
pub fn set_mute(mute: bool) {
    MUTE.store(mute, Ordering::Relaxed);
}

/// Starts the writer thread (idempotent).
pub fn start() {
    TX.get_or_init(|| {
        let (tx, rx) = sync_channel::<Vec<f32>>(48);
        let _ = std::thread::Builder::new().name("xaudio-out".into()).spawn(move || writer(rx));
        Mutex::new(tx)
    });
}

/// Several render drivers (clients of the guest's XAudio engine) each submit their own frame every period;
/// the console's mixer plays them together, so their frames are summed (not played one after the other).
#[derive(Default)]
pub struct DriverMixer {
    queues: Vec<(u32, std::collections::VecDeque<Vec<f32>>)>,
}

impl DriverMixer {
    /// A queue longer than this means the other drivers have stopped: play without waiting for them.
    const LAG: usize = 4;
    const MAX: usize = 16;

    /// Queues one interleaved stereo frame of `driver`; returns the summed frames now complete.
    pub fn push(&mut self, driver: u32, frame: Vec<f32>) -> Vec<Vec<f32>> {
        let i = self.queues.iter().position(|q| q.0 == driver).unwrap_or_else(|| {
            self.queues.push((driver, Default::default()));
            self.queues.len() - 1
        });
        let q = &mut self.queues[i].1;
        q.push_back(frame);
        if q.len() > Self::MAX {
            q.pop_front();
        }
        let mut out = Vec::new();
        loop {
            let ready = self.queues.iter().filter(|q| !q.1.is_empty()).count();
            let lagging = self.queues.iter().any(|q| q.1.len() > Self::LAG);
            if ready == 0 || (ready < self.queues.len() && !lagging) {
                return out;
            }
            let alone = ready < self.queues.len();
            let mut sum: Vec<f32> = Vec::new();
            for q in self.queues.iter_mut().filter_map(|q| q.1.pop_front()) {
                if sum.len() < q.len() {
                    sum.resize(q.len(), 0.0);
                }
                for (a, b) in sum.iter_mut().zip(&q) {
                    *a = (*a + b).clamp(-1.0, 1.0);
                }
            }
            // A frame played without the others that is silent only advances time: emitting it would insert a
            // whole period of silence into the sound the slower driver is still going to submit.
            if alone && sum.iter().all(|v| *v == 0.0) {
                continue;
            }
            out.push(sum);
        }
    }
}

static MIXER: Mutex<Option<DriverMixer>> = Mutex::new(None);

/// Queues one stereo frame of render driver `driver`, mixed with the other drivers' frames.
pub fn submit_driver(driver: u32, samples: Vec<f32>) {
    note_arrival(driver);
    let done = MIXER.lock().unwrap().get_or_insert_with(Default::default).push(driver, samples);
    for f in done {
        submit_stereo(f);
    }
}

static ARRIVALS: Mutex<Vec<(u32, Option<Instant>, u64, u64, u64)>> = Mutex::new(Vec::new());
static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Statistics: per driver, the number of frames and the mean and maximum gap between them (microseconds).
fn note_arrival(driver: u32) {
    let mut a = ARRIVALS.lock().unwrap();
    let i = a.iter().position(|e| e.0 == driver).unwrap_or_else(|| {
        a.push((driver, None, 0, 0, 0));
        a.len() - 1
    });
    let now = Instant::now();
    if let Some(t) = a[i].1 {
        let d = now.duration_since(t).as_micros() as u64;
        a[i].2 += 1;
        a[i].3 += d;
        a[i].4 = a[i].4.max(d);
    }
    a[i].1 = Some(now);
}

/// Queues interleaved stereo samples; dropped when the writer is more than ~250 ms behind.
pub fn submit_stereo(samples: Vec<f32>) {
    start();
    if TX.get().unwrap().lock().unwrap().try_send(samples).is_err() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Downmixes one planar 5.1 frame block (FL, FR, C, LFE, BL, BR: six runs of `n` samples) to interleaved stereo.
pub fn downmix_51(src: &[f32]) -> Vec<f32> {
    const K: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let n = src.len() / 6;
    let ch = |c: usize, i: usize| src[c * n + i];
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let m = ch(2, i) * K;
        out.push((ch(0, i) + m + ch(4, i) * K).clamp(-1.0, 1.0));
        out.push((ch(1, i) + m + ch(5, i) * K).clamp(-1.0, 1.0));
    }
    out
}

fn to_s16(v: f32) -> i16 {
    (v * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

struct Wav {
    f: std::fs::File,
    data: u32,
}

impl Wav {
    fn create(path: &str) -> Option<Wav> {
        let f = std::fs::File::create(path).ok()?;
        let mut w = Wav { f, data: 0 };
        w.header();
        Some(w)
    }
    fn header(&mut self) {
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36 + self.data).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&2u16.to_le_bytes());
        h.extend_from_slice(&RATE.to_le_bytes());
        h.extend_from_slice(&(RATE * 4).to_le_bytes());
        h.extend_from_slice(&4u16.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&self.data.to_le_bytes());
        let pos = self.f.stream_position().unwrap_or(0);
        let _ = self.f.seek(SeekFrom::Start(0));
        let _ = self.f.write_all(&h);
        let _ = self.f.seek(SeekFrom::Start(pos.max(44)));
    }
    fn push(&mut self, s: &[i16]) {
        let bytes: Vec<u8> = s.iter().flat_map(|v| v.to_le_bytes()).collect();
        if self.f.write_all(&bytes).is_ok() {
            self.data += bytes.len() as u32;
        }
    }
}

fn writer(rx: std::sync::mpsc::Receiver<Vec<f32>>) {
    let stats = std::env::var_os("WN_AUDIO_STATS").is_some_and(|v| v != "0");
    let mut wav = std::env::var("WN_XAUDIO_WAV").ok().filter(|s| !s.is_empty()).and_then(|p| Wav::create(&p));
    let mut stream: *mut c_void = std::ptr::null_mut();
    let mut tried = false;
    let (mut samples, mut peak, mut sq) = (0u64, 0f32, 0f64);
    let mut total = 0u64;
    let mut tick = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(buf) => {
                let s16: Vec<i16> = buf.iter().map(|&v| to_s16(v)).collect();
                for &v in &buf {
                    peak = peak.max(v.abs());
                    sq += f64::from(v) * f64::from(v);
                }
                samples += buf.len() as u64;
                if let Some(w) = wav.as_mut() {
                    w.push(&s16);
                }
                if !MUTE.load(Ordering::Relaxed) {
                    if !tried {
                        tried = true;
                        stream = open();
                    }
                    if !stream.is_null() {
                        if let Some(p) = pulse() {
                            let mut err: c_int = 0;
                            // SAFETY: live stream, valid sample slice.
                            if unsafe { (p.write)(stream, s16.as_ptr().cast(), s16.len() * 2, &mut err) } < 0 {
                                eprintln!("[xaudio] write error {err}");
                                stream = std::ptr::null_mut();
                            }
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if tick.elapsed() >= Duration::from_secs(1) {
            tick = Instant::now();
            total += samples;
            if let Some(w) = wav.as_mut() {
                w.header();
            }
            if stats {
                let lat = if stream.is_null() { 0 } else { pulse().map_or(0, |p| { let mut e = 0; unsafe { (p.latency)(stream, &mut e) } }) };
                let mut a = ARRIVALS.lock().unwrap();
                let arr: Vec<String> = a.iter().map(|e| format!("{:x}:n{} mean{}us max{}us", e.0, e.2, e.3 / e.2.max(1), e.4)).collect();
                for e in a.iter_mut() { e.2 = 0; e.3 = 0; e.4 = 0; }
                drop(a);
                eprintln!("[xaudio] latency {} ms, dropped {}, arrivals {}", lat / 1000, DROPPED.load(Ordering::Relaxed), arr.join(" | "));
                let n = samples.max(1) as f64;
                eprintln!(
                    "[xaudio] +{} frames ({} total) peak {:.4} rms {:.4}",
                    samples / 2 / 256,
                    (total / 2) / 256,
                    peak,
                    (sq / n).sqrt()
                );
            }
            (samples, peak, sq) = (0, 0.0, 0.0);
        }
    }
}

fn open() -> *mut c_void {
    let Some(p) = pulse() else {
        eprintln!("[xaudio] libpulse-simple not found; playing silently");
        return std::ptr::null_mut();
    };
    let spec = SampleSpec { format: 3 /* PA_SAMPLE_S16LE */, rate: RATE, channels: 2 };
    let attr = BufferAttr { maxlength: u32::MAX, tlength: RATE * 4 / 10, prebuf: RATE * 4 / 10, minreq: u32::MAX, fragsize: u32::MAX };
    let (name, sname) = (CString::new("waternoose").unwrap(), CString::new("xaudio").unwrap());
    let mut err = 0;
    // SAFETY: valid pointers for the duration of the call; PA_STREAM_PLAYBACK is 1.
    let s = unsafe { (p.new)(std::ptr::null(), name.as_ptr(), 1, std::ptr::null(), sname.as_ptr(), &spec, std::ptr::null(), &attr, &mut err) };
    if s.is_null() {
        eprintln!("[xaudio] no sound server (pulse error {err}); playing silently");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_are_summed_not_interleaved() {
        let mut m = DriverMixer::default();
        // A lone driver plays at once; once a second one is known, frames wait for their peer and are summed.
        assert_eq!(m.push(1, vec![0.25, 0.5]).len(), 1);
        assert!(m.push(2, vec![0.25, 0.0]).is_empty());
        assert_eq!(m.push(1, vec![0.0, 0.0]).len(), 1);
        assert!(m.push(1, vec![0.1]).is_empty());
        let out = m.push(2, vec![0.2]);
        assert_eq!(out.len(), 1);
        assert!((out[0][0] - 0.3).abs() < 1e-6);
        // If one driver goes silent, the other is not held back for ever.
        let played: usize = (0..8).map(|_| m.push(1, vec![0.1]).len()).sum();
        assert!(played >= 4);
    }

    #[test]
    fn silent_frames_of_a_leading_driver_are_not_played_alone() {
        let mut m = DriverMixer::default();
        m.push(1, vec![0.0; 4]);
        m.push(2, vec![0.5; 4]);
        // Driver 1 runs ahead while driver 2 is late: its silent frames must not become gaps in driver 2's sound.
        let played: usize = (0..8).map(|_| m.push(1, vec![0.0; 4]).len()).sum();
        // Only the first one meets driver 2's frame; the lone silent ones are dropped.
        assert_eq!(played, 1);
        let out = m.push(2, vec![0.5; 4]);
        assert_eq!(out.len(), 1);
        assert!(out[0].iter().all(|v| *v == 0.5));
    }

    #[test]
    fn downmix_centre_goes_to_both() {
        // Two samples per channel, planar: FL FR C LFE BL BR.
        let out = downmix_51(&[0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.25, 0.0, 0.0, 0.25]);
        assert_eq!(out.len(), 4);
        let (k, h) = (0.5 * std::f32::consts::FRAC_1_SQRT_2, 0.25 * std::f32::consts::FRAC_1_SQRT_2);
        assert!((out[0] - (k + h)).abs() < 1e-5 && (out[1] - k).abs() < 1e-5);
        assert!(out[2].abs() < 1e-6 && (out[3] - h).abs() < 1e-5);
    }
}
