fn main() {
    // A small C shim over libavformat/libavcodec keeps this crate independent of the FFmpeg ABI
    // (struct layouts differ between major versions); the libraries are the system's, linked dynamically.
    println!("cargo:rerun-if-changed=src/xma.c");
    println!("cargo:rerun-if-changed=src/xma2.c");
    cc::Build::new().file("src/xma.c").file("src/xma2.c").warnings(true).compile("wn_xma");
    for l in ["avformat", "avcodec", "avutil"] {
        println!("cargo:rustc-link-lib={l}");
    }
}
