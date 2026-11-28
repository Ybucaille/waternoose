//! Tests on the real console files under `dumps/` (git-ignored, never committed).
//! Run with `cargo test -p ppc -- --ignored`.

use std::path::Path;
use xex::xex2::{parse_pe, Xex};

fn exec_words(name: &str) -> Option<(Vec<(u32, u32)>, u32)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dumps/extracted/17559").join(name);
    let data = std::fs::read(path).ok()?;
    let img = Xex::parse(&data).unwrap().extract_image().unwrap();
    let pe = parse_pe(&img).unwrap();
    let mut words = vec![];
    for s in pe.sections.iter().filter(|s| s.characteristics & 0x2000_0000 != 0) {
        let a = s.virtual_address as usize;
        for off in (a..a + s.virtual_size as usize).step_by(4) {
            let w = u32::from_be_bytes(img[off..off + 4].try_into().unwrap());
            words.push((pe.image_base + off as u32, w));
        }
    }
    Some((words, pe.image_base))
}

fn check(name: &str) {
    let Some((words, _)) = exec_words(name) else {
        eprintln!("{name} not found, skipping");
        return;
    };
    let mut unknown = 0usize;
    for &(addr, w) in &words {
        let i = ppc::decode(w, addr);
        if !i.is_valid() {
            unknown += 1;
            // the only undecodable words are data (zero padding, small constants)
            assert_eq!(w >> 26, 0, "unexpected unknown word {w:08x} at {addr:#x}");
        }
    }
    assert!(unknown * 50 < words.len(), "{unknown} unknown of {}", words.len());
}

#[test]
#[ignore = "needs dumps/extracted/17559/$flash_dash.xex"]
fn dash_text_decodes() {
    check("$flash_dash.xex");
}

#[test]
#[ignore = "needs dumps/extracted/17559/$flash_xam.xex"]
fn xam_text_decodes() {
    check("$flash_xam.xex");
}
