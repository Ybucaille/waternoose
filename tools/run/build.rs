fn main() {
    // Recompiled modules are dlopen()ed and bind their weak xboxkrnl_* references to symbols
    // exported by this executable.
    println!("cargo:rustc-link-arg-bins=-rdynamic");
}
