//! Static recompiler: finds the functions of an Xbox 360 module and emits C.
//!
//! * [`Image`]: a loaded module (reconstructed PE image, executable ranges, `.pdata`).
//! * [`analyse`]: function discovery and bodies (design spec section 9).
//! * [`codegen`]: C emission for the supported instructions; anything else
//!   becomes a call to `rt_unimplemented` so the output still compiles.

pub mod analyse;
pub mod codegen;
pub mod image;
pub mod jumptable;
pub mod setjmp;

pub use analyse::{analyse, Analysis, Function};
pub use codegen::{emit_function, Stats};
pub use setjmp::JmpFuncs;
pub use image::{Image, Import};
