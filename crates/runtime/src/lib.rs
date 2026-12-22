//! Runtime of recompiled Xbox 360 modules (design spec sections 3, 4, 6 and 14).
//!
//! * [`mem`]: the 4 GiB guest reservation, physical views and allocators.
//! * [`module`]: indirect call tables filled from `<module>_function_table`.
//! * [`thread`]: guest threads (host thread, `PPCContext`, guest stack, PCR and kernel thread block).
//! * [`rt`]: the `rt_*` functions called by generated code.
//! * [`watch`]: one-shot read watch on physical memory.

pub mod alloc;
pub mod ctx;
pub mod mem;
pub mod module;
pub mod rt;
pub mod thread;
pub mod watch;

pub use ctx::{PPCContext, PPCFunc, PPCFuncEntry, PPCImportSlot, PPCVec};

#[cfg(test)]
mod layout {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// Compares the Rust layout with what clang computes for `ppc.h`.
    #[test]
    fn context_layout_matches_header() {
        let dir = std::env::temp_dir().join(format!("wn-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("l.c");
        std::fs::write(
            &src,
            "#include \"ppc.h\"\n#include <stdio.h>\n#include <stddef.h>\nint main(void){printf(\"%zu %zu %zu %zu %zu %zu %zu %zu\",sizeof(PPCContext),offsetof(PPCContext,v),offsetof(PPCContext,cr),offsetof(PPCContext,lr),offsetof(PPCContext,fpscr),offsetof(PPCContext,res_addr),offsetof(PPCContext,res_valid),offsetof(PPCContext,msr));return 0;}",
        )
        .unwrap();
        let inc = concat!(env!("CARGO_MANIFEST_DIR"), "/include");
        let exe = dir.join("l");
        let st = std::process::Command::new("clang").args(["-O0", "-march=x86-64-v2", "-I", inc]).arg(&src).arg("-o").arg(&exe).status();
        let Ok(st) = st else { return }; // no clang: skip
        assert!(st.success());
        let out = std::process::Command::new(&exe).output().unwrap();
        let got: Vec<usize> = String::from_utf8(out.stdout).unwrap().split(' ').map(|s| s.parse().unwrap()).collect();
        let want = vec![
            size_of::<PPCContext>(),
            offset_of!(PPCContext, v),
            offset_of!(PPCContext, cr),
            offset_of!(PPCContext, lr),
            offset_of!(PPCContext, fpscr),
            offset_of!(PPCContext, res_addr),
            offset_of!(PPCContext, res_valid),
            offset_of!(PPCContext, msr),
        ];
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(got, want);
    }
}
