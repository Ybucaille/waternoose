//! Everything specific to Direct3D build 17559 (the boot animation's). Another build gets its own
//! table; nothing else in this crate knows an offset of the device structure.

/// Guest address of the global holding the device pointer (`dev = *DEVICE_GLOBAL`).
pub const DEVICE_GLOBAL: u32 = 0x9807_7954;
/// `dev + 0x2B10`: pointer to the fence mailbox (word 0: last completed fence).
pub const DEV_FENCE_MAILBOX: u32 = 0x2B10;
/// `dev + 0x2B1C`: the next fence number D3D will wait for.
pub const DEV_NEXT_FENCE: u32 = 0x2B1C;
/// `dev + 0x2B90`: count of submissions in flight (`BlockUntilIdle` spins until it is zero).
pub const DEV_IN_FLIGHT: u32 = 0x2B90;
/// `CP_RB_WPTR` in the GPU register window (plain guest memory): the ring write pointer D3D stores.
pub const CP_RB_WPTR: u32 = 0x7FC8_0714;
