//! `sigs <reference.xex> <module.xex> [module name]`: prints the Direct3D address table of a module.

use recomp::image::Image;
use sigs::{match_module, Found};

fn load(p: &str, name: Option<&str>) -> Result<Image, String> {
    let mut i = Image::from_xex(&std::fs::read(p).map_err(|e| format!("{p}: {e}"))?)?;
    if let Some(n) = name {
        i.module = n.into();
    }
    Ok(i)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() < 2 {
        eprintln!("usage: sigs <reference.xex> <module.xex> [module name]");
        std::process::exit(2);
    }
    let (reference, module) = match load(&a[0], None).and_then(|r| Ok((r, load(&a[1], a.get(2).map(String::as_str))?))) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    match match_module(&reference, &module) {
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        Ok(t) => {
            for ((n, f), lv) in t.found.iter().zip(&t.levels) {
                match f {
                    Found::Unique(x) => println!("{n:36} {x:#010x}  level {lv}"),
                    Found::Missing => println!("{n:36} -"),
                    Found::Ambiguous(c) => println!("{n:36} ambiguous ({} candidates) {:x?}", c.len(), &c[..c.len().min(3)]),
                }
            }
            println!("{} of {} unique", t.unique_count(), t.found.len());
            println!("VdGlobalDevice slot {:x?}, VdGlobalXamDevice slot {:x?}", t.device_global, t.xam_device_global);
        }
    }
}
