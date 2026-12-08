//! Kernel exports Far Cry 3 imports and xam does not: each logs its first call and returns success, until the run
//! reaches it and its family gets a real implementation (`docs/fc3.md` section 2).

crate::stubs! { GAME_STUBS;
    0x005d, xboxkrnl_005d, "KeEnableFpuExceptions", 0;
    0x009c, xboxkrnl_009c, "KeSetDisableBoostThread", 0;
    0x00bb, xboxkrnl_00bb, "MmCreateKernelStack", 0;
    0x00bc, xboxkrnl_00bc, "MmDeleteKernelStack", 0;
    0x00e2, xboxkrnl_00e2, "NtPulseEvent", 0;
    0x0225, xboxkrnl_0225, "XMAInitializeContext", 0;
    0x0227, xboxkrnl_0227, "XMAEnableContext", 0;
    0x0228, xboxkrnl_0228, "XMADisableContext", 0;
    0x0229, xboxkrnl_0229, "XMAGetOutputBufferWriteOffset", 0;
    0x022a, xboxkrnl_022a, "XMASetOutputBufferReadOffset", 0;
    0x022b, xboxkrnl_022b, "XMAGetOutputBufferReadOffset", 0;
    0x022c, xboxkrnl_022c, "XMASetOutputBufferValid", 0;
    0x022d, xboxkrnl_022d, "XMAIsOutputBufferValid", 0;
    0x022e, xboxkrnl_022e, "XMASetInputBuffer0Valid", 0;
    0x022f, xboxkrnl_022f, "XMAIsInputBuffer0Valid", 0;
    0x0230, xboxkrnl_0230, "XMASetInputBuffer1Valid", 0;
    0x0231, xboxkrnl_0231, "XMAIsInputBuffer1Valid", 0;
}
