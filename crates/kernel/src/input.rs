//! `XInputd*`: the controller surface of the kernel, one wired gamepad on port 0.
//!
//! The host feeds the pad with [`set_pad_state`] (any thread); xam reads it through `XInputdReadState`.
//! xam's own `XInputGetState`/`XInputGetCapabilities`/`XInputSetState` sit on top of these exports and
//! on a table of bound devices that the kernel fills by calling the callback xam registers with
//! `DrvSetUserBindingCallback` (the arrival of a device). The prototypes below were read off xam's
//! call sites in the recompiled code (nothing here comes from a header); what is inferred is marked.

use runtime::{mem, rt, thread};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Handle xam holds for the one controller (inferred: opaque to xam, only compared and passed back).
pub const DEVICE_HANDLE: u32 = 0x0000_0101;
/// Binding id given to xam's user-binding callback with the pad (any non-zero value; see `set_binding_callback`).
const BINDING_ID: u32 = 1;
/// `STATUS_DEVICE_NOT_CONNECTED`, which xam maps to `ERROR_DEVICE_NOT_CONNECTED` (1167).
pub const STATUS_DEVICE_NOT_CONNECTED: u32 = 0xC000_009D;

pub const DPAD_UP: u16 = 0x0001;
pub const DPAD_DOWN: u16 = 0x0002;
pub const DPAD_LEFT: u16 = 0x0004;
pub const DPAD_RIGHT: u16 = 0x0008;
pub const START: u16 = 0x0010;
pub const BACK: u16 = 0x0020;
pub const LEFT_THUMB: u16 = 0x0040;
pub const RIGHT_THUMB: u16 = 0x0080;
pub const LEFT_SHOULDER: u16 = 0x0100;
pub const RIGHT_SHOULDER: u16 = 0x0200;
pub const GUIDE: u16 = 0x0400;
pub const BUTTON_A: u16 = 0x1000;
pub const BUTTON_B: u16 = 0x2000;
pub const BUTTON_X: u16 = 0x4000;
pub const BUTTON_Y: u16 = 0x8000;

/// A gamepad as the host sees it: XInput button bits, triggers 0..=255, sticks -32768..=32767.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PadState {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

struct Port {
    connected: bool,
    state: PadState,
    packet: u32,
    /// Last `XInputdWriteState` request (motor speeds, 16 bits each; inferred order: left, right).
    vibration: (u16, u16),
}

static PORTS: Mutex<[Port; 4]> = Mutex::new([const { Port { connected: false, state: PadState { buttons: 0, left_trigger: 0, right_trigger: 0, thumb_lx: 0, thumb_ly: 0, thumb_rx: 0, thumb_ry: 0 }, packet: 0, vibration: (0, 0) } }; 4]);

/// Host API: sets the state of `port` (0..=3; only port 0 is wired to a device xam knows). The packet number
/// advances only when the state changes, as on the console.
pub fn set_pad_state(port: usize, state: PadState) {
    if let Some(p) = PORTS.lock().unwrap().get_mut(port) {
        if p.state != state {
            p.state = state;
            p.packet = p.packet.wrapping_add(1);
        }
    }
}

/// Host API: plugs or unplugs the pad of `port` (port 0 starts plugged in once the driver is up).
pub fn set_connected(port: usize, connected: bool) {
    if let Some(p) = PORTS.lock().unwrap().get_mut(port) {
        p.connected = connected;
    }
}

/// Host API: the last vibration the guest asked for on `port` (left, right motor, 0..=65535).
pub fn vibration(port: usize) -> (u16, u16) {
    PORTS.lock().unwrap().get(port).map_or((0, 0), |p| p.vibration)
}

fn port_of(device: u32) -> Option<usize> {
    (device == DEVICE_HANDLE).then_some(0)
}

/// `XINPUT_GAMEPAD`, 12 bytes, big-endian: buttons u16, triggers u8 x2, sticks s16 x4.
pub fn encode_gamepad(s: &PadState) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[0..2].copy_from_slice(&s.buttons.to_be_bytes());
    b[2] = s.left_trigger;
    b[3] = s.right_trigger;
    b[4..6].copy_from_slice(&s.thumb_lx.to_be_bytes());
    b[6..8].copy_from_slice(&s.thumb_ly.to_be_bytes());
    b[8..10].copy_from_slice(&s.thumb_rx.to_be_bytes());
    b[10..12].copy_from_slice(&s.thumb_ry.to_be_bytes());
    b
}

/// `XINPUT_CAPABILITIES` (20 bytes) of a wired gamepad: type 1, subtype 1 (gamepad), no flags, the
/// masks of the reachable inputs in the gamepad slot and full-range vibration. The masks are the values
/// a retail controller reports (inferred from public captures, xam only copies them).
pub fn encode_capabilities() -> [u8; 20] {
    let mut b = [0u8; 20];
    b[0] = 1; // XINPUT_DEVTYPE_GAMEPAD
    b[1] = 1; // XINPUT_DEVSUBTYPE_GAMEPAD
    b[2..4].copy_from_slice(&0u16.to_be_bytes()); // flags
    let mask = PadState { buttons: 0xF3FF, left_trigger: 0xFF, right_trigger: 0xFF, thumb_lx: -64, thumb_ly: -64, thumb_rx: -64, thumb_ry: -64 };
    b[4..16].copy_from_slice(&encode_gamepad(&mask));
    b[16..18].copy_from_slice(&0xFF00u16.to_be_bytes()); // left motor
    b[18..20].copy_from_slice(&0xFF00u16.to_be_bytes()); // right motor
    b
}

/// `XInputdGetCapabilities(device, XINPUT_CAPABILITIES *out, int *flag)`: xam zeroes 32 bytes first.
/// `flag` (inferred: "input restricted", makes xam consult a title check) is reported as 0.
fn get_capabilities(device: u32, out: u32, flag: u32) -> u32 {
    let Some(port) = port_of(device) else { return STATUS_DEVICE_NOT_CONNECTED };
    if !PORTS.lock().unwrap()[port].connected {
        return STATUS_DEVICE_NOT_CONNECTED;
    }
    if out != 0 {
        mem::write_bytes(out, &encode_capabilities());
    }
    if flag != 0 {
        mem::w32(flag, 0);
    }
    0
}

/// `XInputdReadState(device, u32 *packet, XINPUT_GAMEPAD *pad, int *flag)`: xam passes `out` and `out + 4`
/// (the layout of `XINPUT_STATE`). `flag` as above.
fn read_state(device: u32, packet: u32, pad: u32, flag: u32) -> u32 {
    let Some(port) = port_of(device) else { return STATUS_DEVICE_NOT_CONNECTED };
    let (state, n) = {
        let p = &PORTS.lock().unwrap()[port];
        if !p.connected {
            return STATUS_DEVICE_NOT_CONNECTED;
        }
        (p.state, p.packet)
    };
    if packet != 0 {
        mem::w32(packet, n);
    }
    if pad != 0 {
        mem::write_bytes(pad, &encode_gamepad(&state));
    }
    if flag != 0 {
        mem::w32(flag, 0);
    }
    0
}

/// `XInputdWriteState(device, mode, a, b, c, d)`: xam's `XInputSetState` forwards the four values it
/// derives from `XINPUT_VIBRATION` (inferred: `a` and `b` are the left and right motor speeds).
fn write_state(device: u32, a: u32, b: u32) -> u32 {
    let Some(port) = port_of(device) else { return STATUS_DEVICE_NOT_CONNECTED };
    PORTS.lock().unwrap()[port].vibration = (a as u16, b as u16);
    0
}

/// Where xam keeps the pointer to its per-user device table (xam image 17559).
const XAM_DEVICE_TABLE_POINTER: u32 = 0x81A8_2FF4;

/// xam's table of signed-in users (image 17559): 656-byte records from here, indexed by user (read off
/// `XamUserGetSigninInfo` and `XamUserGetName`).
const XAM_USER_TABLE: u32 = 0x81AA_28E0;
/// Offline XUID of the local profile (high nibble 0xE = offline account).
pub const LOCAL_XUID: u64 = 0xE000_0000_0000_0001;
const LOCAL_GAMERTAG: &str = "Player";

static LOCAL_USER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Host API: sign the local profile in once the pad arrives (`game` role; the dashboard stays signed out).
pub fn enable_local_user() {
    LOCAL_USER.store(true, Ordering::SeqCst);
}

/// There is no profile package to load, so the pad's user is signed in as a local, offline profile straight in
/// xam's user record (`+0` state, bit 0 = signed in, bit 1 clear = no Live; `+8` offline XUID; `+0x1c` UTF-16
/// gamertag). Without it a title that asks for a user at "Press Start" (Far Cry 3: `XamUserGetSigninInfo` then
/// `XamShowSigninUI`, whose scene never appears here) never gets past its title screen.
fn sign_in_local_user() {
    let rec = XAM_USER_TABLE;
    mem::write_bytes(rec + 0x8, &LOCAL_XUID.to_be_bytes());
    // 15 UTF-16 characters, big-endian (`XamUserGetName` copies 0x1e bytes and narrows them: an ASCII name there
    // read as wide characters comes out as "???").
    let mut name = [0u8; 0x1e];
    for (i, ch) in LOCAL_GAMERTAG.encode_utf16().take(14).enumerate() {
        name[2 * i..2 * i + 2].copy_from_slice(&ch.to_be_bytes());
    }
    mem::write_bytes(rec + 0x1c, &name);
    mem::w32(rec, 1);
}

/// Callback xam registered with `DrvSetUserBindingCallback`; `0` until then.
static BINDING_CALLBACK: AtomicU32 = AtomicU32::new(0);

/// `DrvSetUserBindingCallback(callback)`: xam wants `callback(0, device, type, removed, out)` for every
/// device that arrives (`removed` = 0) or leaves. The arrival of the pad is announced from a kernel thread
/// once xam's table exists, because xam builds the table the callback fills after registering it.
fn set_binding_callback(cb: u32) {
    if BINDING_CALLBACK.swap(cb, Ordering::SeqCst) != 0 || cb == 0 {
        return;
    }
    let blocks = thread::new_blocks(0x10000, cb);
    thread::spawn("kernel-input", blocks, move |ctx| {
        // xam's table of bound devices (pointer at 0x81A82FF4, read off its lookups) exists once its init ran.
        while mem::r32(XAM_DEVICE_TABLE_POINTER) == 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        set_connected(0, true);
        // type 0 = gamepad slot of xam's per-user table (inferred from its lookups: ReadState and Notify ask for 0).
        // The first argument is the binding id xam stores in the slot's first word: it must not be 0, which
        // xam's search takes for the (zeroed) word of a free slot, so the pad would land in the last slot (user 3)
        // instead of the first free one (user 0), and a title polling user 0 would see no pad.
        let r = rt::guest_call_args(ctx, cb, &[BINDING_ID, DEVICE_HANDLE, 0, 0, 0]);
        if LOCAL_USER.load(Ordering::SeqCst) {
            sign_in_local_user();
        }
        if std::env::var_os("WN_KTRACE").is_some() {
            eprintln!("[input] pad arrival announced to xam (callback {cb:#x}) -> {r:#x}");
        }
    })
    .expect("input thread");
}

crate::exports! { EXPORTS;
    0x01e5, xboxkrnl_01e5, "XInputdGetCapabilities", |c| { let r = get_capabilities(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x01e6, xboxkrnl_01e6, "XInputdReadState", |c| { let r = read_state(c.arg(3), c.arg(4), c.arg(5), c.arg(6)); c.ret(r) };
    0x01e7, xboxkrnl_01e7, "XInputdWriteState", |c| { let r = write_state(c.arg(3), c.arg(5), c.arg(6)); c.ret(r) };
    // (device, notification token): xam registers the device for its notifications; the pad's changes are
    // polled by xam, nothing to arm here.
    0x01e8, xboxkrnl_01e8, "XInputdNotify", |c| { let r = if port_of(c.arg(3)).is_some() { 0 } else { STATUS_DEVICE_NOT_CONNECTED }; c.ret(r) };
    0x020d, xboxkrnl_020d, "DrvSetUserBindingCallback", |c| { set_binding_callback(c.arg(3)); c.ret(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamepad_is_big_endian() {
        let s = PadState { buttons: BUTTON_A | DPAD_UP, left_trigger: 0x11, right_trigger: 0x22, thumb_lx: 0x0102, thumb_ly: -2, thumb_rx: 0x7FFF, thumb_ry: i16::MIN };
        assert_eq!(encode_gamepad(&s), [0x10, 0x01, 0x11, 0x22, 0x01, 0x02, 0xFF, 0xFE, 0x7F, 0xFF, 0x80, 0x00]);
    }

    #[test]
    fn capabilities_describe_a_gamepad() {
        let b = encode_capabilities();
        assert_eq!(&b[..4], &[1, 1, 0, 0]);
        assert_eq!(&b[4..6], &[0xF3, 0xFF]);
        assert_eq!(&b[6..8], &[0xFF, 0xFF]);
        assert_eq!(&b[8..10], &[0xFF, 0xC0]);
        assert_eq!(&b[16..], &[0xFF, 0x00, 0xFF, 0x00]);
    }

    #[test]
    fn packet_advances_only_on_change() {
        let s = PadState { buttons: START, ..Default::default() };
        set_pad_state(3, PadState::default());
        let before = PORTS.lock().unwrap()[3].packet;
        set_pad_state(3, s);
        set_pad_state(3, s);
        assert_eq!(PORTS.lock().unwrap()[3].packet, before.wrapping_add(1));
    }
}
