//! Native `xboxkrnl` surface (design spec section 3 of `docs/bootanim.md`).
//!
//! Every export is `extern "C" fn xboxkrnl_<ordinal:04x>(c: *mut PPCContext)`: arguments in `r3..r10`,
//! result in `r3`. The launcher is linked with `-rdynamic`, so the weak references of a recompiled
//! module's import thunks bind to these functions when the module is `dlopen`ed.

pub mod ani;
pub mod dash_support;
pub mod exports;
pub mod fibers;
pub mod fs;
pub mod fmt;
pub mod input;
pub mod memory;
pub mod misc;
pub mod pm4;
pub mod modules;
pub mod sync;
pub mod threads;
pub mod vars;
pub mod video;
pub mod game_stubs;
pub mod xam_stubs;
pub mod xam_content;
pub mod xam_trace;
pub mod xma;
pub mod xconfig;
pub mod xecrypt;
pub mod xam_support;

include!(concat!(env!("OUT_DIR"), "/names.rs"));

pub use exports::{call_counts, summary};
pub use runtime::PPCContext;

/// Initialises guest memory, kernel variables and the clock. Call once, before loading modules.
pub fn init() -> Result<(), String> {
    runtime::mem::init()?;
    runtime::rt::install_fault_handler();
    runtime::rt::set_import_namer(|lib, ord| (lib.starts_with("xboxkrnl")).then(|| exports::name_of(ord)).flatten());
    runtime::rt::set_fatal_hook(|| {
        eprint!("{}", sync::wait_report());
        eprintln!("{}", summary());
    });
    vars::init();
    xma::init();
    Ok(())
}

/// Returns the guest address standing for the kernel variable import `ordinal` of `library`.
pub fn variable_address(library: &str, ordinal: u32) -> Option<u32> {
    library.starts_with("xboxkrnl").then(|| vars::address(ordinal)).flatten()
}

/// Forces the linker to keep every export (they are referenced by name from generated code only).
pub fn link_anchor() -> usize {
    exports::all().len()
}
