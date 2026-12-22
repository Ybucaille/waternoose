//! Kernel exports Far Cry 3 imports and xam does not: each logs its first call and returns success, until the run
//! reaches it and its family gets a real implementation (`docs/fc3.md` section 2).

crate::stubs! { GAME_STUBS;
    0x005d, xboxkrnl_005d, "KeEnableFpuExceptions", 0;
    0x009c, xboxkrnl_009c, "KeSetDisableBoostThread", 0;
    0x00e2, xboxkrnl_00e2, "NtPulseEvent", 0;
}
