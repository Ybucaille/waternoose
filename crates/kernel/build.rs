//! Reads the ordinal names of `xboxkrnl` from the fetched Xenia clone (never committed) and
//! generates a table used only for messages. Without the clone the table is empty.

use std::fmt::Write;

fn main() {
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let inc = std::path::Path::new(&root).join("../../target/xenia-tests/src/xenia/kernel/xboxkrnl/xboxkrnl_table.inc");
    println!("cargo:rerun-if-changed={}", inc.display());
    let mut out = String::from("pub static ORDINAL_NAMES: &[(u32, &str)] = &[\n");
    if let Ok(text) = std::fs::read_to_string(&inc) {
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("XE_EXPORT(xboxkrnl, 0x") else { continue };
            let Some((ord, rest)) = rest.split_once(',') else { continue };
            let Some(name) = rest.split(',').next() else { continue };
            let _ = writeln!(out, "    (0x{ord}, \"{}\"),", name.trim());
        }
    }
    out.push_str("];\n");
    let dest = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("names.rs");
    std::fs::write(dest, out).unwrap();
}
