//! Host side of the controller: a gamepad polled through `gilrs` (evdev) and the window's keyboard as a
//! fallback, merged into one XInput pad fed to the kernel (`kernel::input::set_pad_state`, port 0).
//! Independent of the D3D code: the window forwards its key events to [`key_event`], [`start`] runs the poll.
//!
//! Keyboard mapping: arrows = D-pad, Enter = A, Escape = B, X = X, Tab = Y, Space = Start, Backspace = Back,
//! Q / E = left / right bumper, F1 = Guide, WASD = left stick, Z / C = left / right trigger.

use gilrs::{Axis, Button, Gilrs};
use kernel::input::{self, PadState};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use winit::keyboard::KeyCode;

/// Keys held, one bit per entry of [`KEYS`].
static HELD: AtomicU32 = AtomicU32::new(0);

const KEYS: [KeyCode; 19] = [
    KeyCode::ArrowUp, KeyCode::ArrowDown, KeyCode::ArrowLeft, KeyCode::ArrowRight, KeyCode::Enter, KeyCode::Escape,
    KeyCode::KeyX, KeyCode::Tab, KeyCode::Space, KeyCode::Backspace, KeyCode::KeyQ, KeyCode::KeyE, KeyCode::F1,
    KeyCode::KeyW, KeyCode::KeyA, KeyCode::KeyS, KeyCode::KeyD, KeyCode::KeyZ, KeyCode::KeyC,
];

/// Records a key of the window (`pressed` false on release).
pub fn key_event(key: KeyCode, pressed: bool) {
    if let Some(i) = KEYS.iter().position(|k| *k == key) {
        if pressed {
            HELD.fetch_or(1 << i, Ordering::Relaxed);
        } else {
            HELD.fetch_and(!(1 << i), Ordering::Relaxed);
        }
    }
}

fn keyboard_state() -> PadState {
    let h = HELD.load(Ordering::Relaxed);
    let on = |k: KeyCode| KEYS.iter().position(|x| *x == k).is_some_and(|i| h & (1 << i) != 0);
    let table = [
        (KeyCode::ArrowUp, input::DPAD_UP), (KeyCode::ArrowDown, input::DPAD_DOWN), (KeyCode::ArrowLeft, input::DPAD_LEFT),
        (KeyCode::ArrowRight, input::DPAD_RIGHT), (KeyCode::Enter, input::BUTTON_A), (KeyCode::Escape, input::BUTTON_B),
        (KeyCode::KeyX, input::BUTTON_X), (KeyCode::Tab, input::BUTTON_Y), (KeyCode::Space, input::START),
        (KeyCode::Backspace, input::BACK), (KeyCode::KeyQ, input::LEFT_SHOULDER), (KeyCode::KeyE, input::RIGHT_SHOULDER),
        (KeyCode::F1, input::GUIDE),
    ];
    let mut s = PadState::default();
    for (k, b) in table {
        if on(k) {
            s.buttons |= b;
        }
    }
    let axis = |neg: KeyCode, pos: KeyCode| i16::from(on(pos)) * 32767 - i16::from(on(neg)) * 32767;
    s.thumb_lx = axis(KeyCode::KeyA, KeyCode::KeyD);
    s.thumb_ly = axis(KeyCode::KeyS, KeyCode::KeyW);
    s.left_trigger = if on(KeyCode::KeyZ) { 255 } else { 0 };
    s.right_trigger = if on(KeyCode::KeyC) { 255 } else { 0 };
    s
}

fn stick(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

fn gamepad_state(g: &gilrs::Gamepad) -> PadState {
    let map = [
        (Button::DPadUp, input::DPAD_UP), (Button::DPadDown, input::DPAD_DOWN), (Button::DPadLeft, input::DPAD_LEFT),
        (Button::DPadRight, input::DPAD_RIGHT), (Button::Start, input::START), (Button::Select, input::BACK),
        (Button::LeftThumb, input::LEFT_THUMB), (Button::RightThumb, input::RIGHT_THUMB),
        (Button::LeftTrigger, input::LEFT_SHOULDER), (Button::RightTrigger, input::RIGHT_SHOULDER),
        (Button::Mode, input::GUIDE), (Button::South, input::BUTTON_A), (Button::East, input::BUTTON_B),
        (Button::West, input::BUTTON_X), (Button::North, input::BUTTON_Y),
    ];
    let mut s = PadState::default();
    for (b, bit) in map {
        if g.is_pressed(b) {
            s.buttons |= bit;
        }
    }
    let trigger = |b: Button| g.button_data(b).map_or(0, |d| (d.value().clamp(0.0, 1.0) * 255.0) as u8);
    s.left_trigger = trigger(Button::LeftTrigger2).max(if g.is_pressed(Button::LeftTrigger2) { 255 } else { 0 });
    s.right_trigger = trigger(Button::RightTrigger2).max(if g.is_pressed(Button::RightTrigger2) { 255 } else { 0 });
    s.thumb_lx = stick(g.value(Axis::LeftStickX));
    s.thumb_ly = stick(g.value(Axis::LeftStickY));
    s.thumb_rx = stick(g.value(Axis::RightStickX));
    s.thumb_ry = stick(g.value(Axis::RightStickY));
    s
}

/// How long a scripted press lasts.
const SCRIPT_PRESS: Duration = Duration::from_millis(150);

/// `WN_PAD_SCRIPT`: `seconds:BUTTON` entries, comma separated (`8:A,12:DOWN`); the button is held about 150 ms
/// from that many seconds after the poll starts. Works without a window.
fn parse_script(text: &str) -> Vec<(Duration, u16)> {
    text.split(',')
        .filter_map(|e| {
            let (t, b) = e.trim().split_once(':')?;
            let bit = match b.trim().to_ascii_uppercase().as_str() {
                "A" => input::BUTTON_A, "B" => input::BUTTON_B, "X" => input::BUTTON_X, "Y" => input::BUTTON_Y,
                "UP" => input::DPAD_UP, "DOWN" => input::DPAD_DOWN, "LEFT" => input::DPAD_LEFT, "RIGHT" => input::DPAD_RIGHT,
                "START" => input::START, "BACK" => input::BACK, "LB" => input::LEFT_SHOULDER, "RB" => input::RIGHT_SHOULDER,
                "GUIDE" => input::GUIDE, "LS" => input::LEFT_THUMB, "RS" => input::RIGHT_THUMB,
                _ => return None,
            };
            Some((Duration::from_secs_f64(t.trim().parse().ok()?), bit))
        })
        .collect()
}

fn script() -> &'static [(Duration, u16)] {
    static S: OnceLock<Vec<(Duration, u16)>> = OnceLock::new();
    S.get_or_init(|| std::env::var("WN_PAD_SCRIPT").map(|t| parse_script(&t)).unwrap_or_default())
}

/// Buttons the script holds `at` after the poll started.
fn script_buttons(script: &[(Duration, u16)], at: Duration) -> u16 {
    script.iter().filter(|(t, _)| at >= *t && at < *t + SCRIPT_PRESS).fold(0, |a, (_, b)| a | b)
}

/// Whether `WN_PAD_SCRIPT` holds at least one valid entry.
pub fn has_script() -> bool {
    !script().is_empty()
}

/// Merges two pads: buttons OR-ed, the larger deflection wins on each analogue input.
fn merge(a: PadState, b: PadState) -> PadState {
    let big = |x: i16, y: i16| if x.unsigned_abs() >= y.unsigned_abs() { x } else { y };
    PadState {
        buttons: a.buttons | b.buttons,
        left_trigger: a.left_trigger.max(b.left_trigger),
        right_trigger: a.right_trigger.max(b.right_trigger),
        thumb_lx: big(a.thumb_lx, b.thumb_lx),
        thumb_ly: big(a.thumb_ly, b.thumb_ly),
        thumb_rx: big(a.thumb_rx, b.thumb_rx),
        thumb_ry: big(a.thumb_ry, b.thumb_ry),
    }
}

/// Starts the poll thread (125 Hz). Without a gamepad (or without evdev access) the keyboard alone drives the pad.
pub fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(spawn_poll);
}

fn spawn_poll() {
    let t0 = Instant::now();
    std::thread::Builder::new()
        .name("host-input".into())
        .spawn(move || {
            let mut gilrs = match Gilrs::new() {
                Ok(g) => Some(g),
                Err(e) => {
                    eprintln!("[input] no gamepad backend ({e}); keyboard only");
                    None
                }
            };
            loop {
                let mut pad = keyboard_state();
                pad.buttons |= script_buttons(script(), t0.elapsed());
                if let Some(g) = gilrs.as_mut() {
                    while g.next_event().is_some() {}
                    if let Some((_, gp)) = g.gamepads().find(|(_, gp)| gp.is_connected()) {
                        pad = merge(gamepad_state(&gp), pad);
                    }
                }
                input::set_pad_state(0, pad);
                std::thread::sleep(Duration::from_millis(8));
            }
        })
        .expect("host input thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_maps_to_xinput_bits() {
        key_event(KeyCode::Enter, true);
        key_event(KeyCode::ArrowUp, true);
        let s = keyboard_state();
        assert_eq!(s.buttons, input::BUTTON_A | input::DPAD_UP);
        key_event(KeyCode::Enter, false);
        key_event(KeyCode::ArrowUp, false);
        assert_eq!(keyboard_state(), PadState::default());
    }

    #[test]
    fn script_presses_then_releases() {
        let s = parse_script("8:A, 12:down,bad,14:RIGHT");
        assert_eq!(s.len(), 3);
        assert_eq!(script_buttons(&s, Duration::from_secs(7)), 0);
        assert_eq!(script_buttons(&s, Duration::from_millis(8100)), input::BUTTON_A);
        assert_eq!(script_buttons(&s, Duration::from_millis(8200)), 0);
        assert_eq!(script_buttons(&s, Duration::from_secs(12)), input::DPAD_DOWN);
    }

    #[test]
    fn merge_keeps_the_larger_deflection() {
        let a = PadState { thumb_lx: -30000, buttons: input::START, ..Default::default() };
        let b = PadState { thumb_lx: 100, buttons: input::BACK, ..Default::default() };
        let m = merge(a, b);
        assert_eq!((m.thumb_lx, m.buttons), (-30000, input::START | input::BACK));
    }
}
