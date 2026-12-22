//! Export registry: the macros that define `xboxkrnl_<ordinal>` functions, call counters and names.

use runtime::PPCFunc;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Export {
    pub ordinal: u32,
    pub name: &'static str,
    /// Name of the exported symbol (`xboxkrnl_<ordinal:04x>`).
    pub symbol: &'static str,
    pub stub: bool,
    pub func: PPCFunc,
}

pub(crate) static COUNTS: [AtomicU64; 0x400] = [const { AtomicU64::new(0) }; 0x400];

static TRACE: std::sync::OnceLock<std::sync::atomic::AtomicBool> = std::sync::OnceLock::new();

/// True when `WN_KTRACE` is set: every kernel call is logged with its arguments and result.
pub fn tracing() -> bool {
    TRACE.get_or_init(|| std::sync::atomic::AtomicBool::new(std::env::var_os("WN_KTRACE").is_some())).load(Ordering::Relaxed)
}

/// Turns the kernel call log on or off while running (`WN_XAMTRACE` plus `WN_KTRACE_AFTER_SELECT`).
pub fn set_tracing(on: bool) {
    TRACE.get_or_init(|| std::sync::atomic::AtomicBool::new(false)).store(on, Ordering::Relaxed);
}

pub fn trace_call(name: &str, c: &runtime::PPCContext) {
    let t = std::thread::current();
    eprintln!("[k {}] {name}({:#x}, {:#x}, {:#x}, {:#x}, {:#x}, {:#x}, {:#x}) lr={:#x}", t.name().unwrap_or("?"), c.r[3] as u32, c.r[4] as u32, c.r[5] as u32, c.r[6] as u32, c.r[7] as u32, c.r[8] as u32, c.r[9] as u32, c.lr as u32);
    if matches!(name, "NtSetEvent" | "NtWaitForSingleObjectEx" | "NtResetEvent" | "NtPulseEvent" | "NtClearEvent") {
        let obj = crate::sync::resolve(&crate::sync::lock(), c.r[3] as u32);
        eprintln!("[k {}] H {name} {:#x} = {:#x}", t.name().unwrap_or("?"), c.r[3] as u32, obj.unwrap_or(0));
    }
    if name.contains("Wait") && std::env::var_os("WN_KTRACE_STACK").is_some() {
        let mut sp = c.r[1] as u32;
        let mut chain = String::new();
        for _ in 0..8 {
            let bc = runtime::mem::r32(sp);
            if bc <= sp || bc == 0 { break; }
            chain.push_str(&format!(" {}", crate::modules::describe_address(runtime::mem::r32(bc.wrapping_sub(8)))));
            sp = bc;
        }
        eprintln!("[k {}]   stack:{chain}", t.name().unwrap_or("?"));
    }
}

pub fn trace_ret(name: &str, c: &runtime::PPCContext) {
    eprintln!("[k {}] {name} -> {:#x}", std::thread::current().name().unwrap_or("?"), c.r[3] as u32);
}

/// Records a call; the first call of a stub is logged.
pub fn note_call(ordinal: u32, name: &str, stub: bool) {
    let prev = COUNTS[ordinal as usize & 0x3ff].fetch_add(1, Ordering::Relaxed);
    if prev == 0 && stub {
        eprintln!("[kernel] stub {name} ({ordinal:#x}) called for the first time");
    }
}

/// Defines kernel exports. Each entry: `ordinal, symbol, "Name", |c| body`.
#[macro_export]
macro_rules! exports {
    ($table:ident; $( $ord:literal, $sym:ident, $name:literal, |$c:ident| $body:expr ;)*) => {
        $(
            #[no_mangle]
            #[allow(unreachable_code, clippy::not_unsafe_ptr_arg_deref, clippy::no_effect, clippy::diverging_sub_expression)]
            pub extern "C" fn $sym(cp: *mut $crate::PPCContext) {
                $crate::exports::note_call($ord, $name, false);
                // SAFETY: recompiled code passes its live context.
                let $c: &mut $crate::PPCContext = unsafe { &mut *cp };
                if $crate::exports::tracing() { $crate::exports::trace_call($name, $c); }
                $body;
                if $crate::exports::tracing() { $crate::exports::trace_ret($name, $c); }
            }
        )*
        pub static $table: &[$crate::exports::Export] = &[
            $( $crate::exports::Export { ordinal: $ord, name: $name, symbol: stringify!($sym), stub: false, func: $sym }, )*
        ];
    };
}

/// Defines stubs returning a constant in `r3`: `ordinal, symbol, "Name", value`.
#[macro_export]
macro_rules! stubs {
    ($table:ident; $( $ord:literal, $sym:ident, $name:literal, $ret:expr ;)*) => {
        $(
            #[no_mangle]
            #[allow(clippy::not_unsafe_ptr_arg_deref)]
            pub extern "C" fn $sym(cp: *mut $crate::PPCContext) {
                $crate::exports::note_call($ord, $name, true);
                // SAFETY: recompiled code passes its live context.
                let ret = ($ret) as u32 as u64;
                // SAFETY: recompiled code passes its live context.
                let c: &mut $crate::PPCContext = unsafe { &mut *cp };
                c.r[3] = ret;
                if $crate::exports::tracing() { $crate::exports::trace_call($name, c); }
            }
        )*
        pub static $table: &[$crate::exports::Export] = &[
            $( $crate::exports::Export { ordinal: $ord, name: $name, symbol: stringify!($sym), stub: true, func: $sym }, )*
        ];
    };
}

/// Every export of the kernel layer.
pub fn all() -> Vec<&'static Export> {
    [
        crate::ani::EXPORTS,
        crate::sync::EXPORTS,
        crate::fibers::EXPORTS,
        crate::fs::EXPORTS,
        crate::fmt::EXPORTS,
        crate::input::EXPORTS,
        crate::dash_support::EXPORTS,
        crate::dash_support::STUBS,
        crate::threads::EXPORTS,
        crate::memory::EXPORTS,
        crate::misc::EXPORTS,
        crate::misc::STUBS,
        crate::modules::EXPORTS,
        crate::video::EXPORTS,
        crate::video::STUBS,
        crate::xam_stubs::XAM_STUBS,
        crate::game_stubs::GAME_STUBS,
        crate::xam_support::EXPORTS,
        crate::xma::EXPORTS,
        crate::xecrypt::EXPORTS,
    ]
    .into_iter()
    .flatten()
    .collect()
}

pub fn name_of(ordinal: u32) -> Option<String> {
    all()
        .iter()
        .find(|e| e.ordinal == ordinal)
        .map(|e| e.name.to_string())
        .or_else(|| crate::ORDINAL_NAMES.iter().find(|(o, _)| *o == ordinal).map(|(_, n)| n.to_string()))
}

/// `(ordinal, name, calls)` for every export called at least once, sorted by ordinal.
pub fn call_counts() -> Vec<(u32, String, u64)> {
    let mut v = Vec::new();
    for (i, n) in COUNTS.iter().enumerate() {
        let n = n.load(Ordering::Relaxed);
        if n > 0 {
            v.push((i as u32, name_of(i as u32).unwrap_or_else(|| "?".into()), n));
        }
    }
    v
}

/// Human-readable summary of kernel calls.
pub fn summary() -> String {
    let counts = call_counts();
    let mut s = format!("[kernel] {} exports called, {} calls in total\n", counts.len(), counts.iter().map(|c| c.2).sum::<u64>());
    for (o, n, c) in &counts {
        s.push_str(&format!("  {o:04x} {n:<44} {c}\n"));
    }
    s.push_str(&crate::video::report());
    s.push_str(&crate::pm4::report());
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 104 function imports of the boot animation (`xboxkrnl`).
    const BOOTANIM_IMPORTS: &[u32] = &[0x0003, 0x000d, 0x0010, 0x0015, 0x0019, 0x0029, 0x004d, 0x0052, 0x0053, 0x005a, 0x005f, 0x0066, 0x006b, 0x006c, 0x006f, 0x0074, 0x007b, 0x007d, 0x0083, 0x0085, 0x0088, 0x0089, 0x008f, 0x0092, 0x0097, 0x0099, 0x009a, 0x009d, 0x00af, 0x00b0, 0x00b1, 0x00b3, 0x00b4, 0x00ba, 0x00bd, 0x00be, 0x00cc, 0x00cf, 0x00d1, 0x00d2, 0x00da, 0x00dc, 0x00df, 0x00e4, 0x00e7, 0x00e8, 0x00ee, 0x00ef, 0x00f0, 0x00f1, 0x00f7, 0x00fd, 0x00ff, 0x0103, 0x0104, 0x0105, 0x0110, 0x011b, 0x0125, 0x0126, 0x012c, 0x012e, 0x0130, 0x0135, 0x0136, 0x013a, 0x013b, 0x014d, 0x018a, 0x0196, 0x0197, 0x0199, 0x01a1, 0x01a5, 0x01b1, 0x01b4, 0x01b6, 0x01b9, 0x01ba, 0x01bd, 0x01c2, 0x01c3, 0x01c5, 0x01c6, 0x01c7, 0x01c9, 0x01ca, 0x01d3, 0x01d4, 0x01d5, 0x01d9, 0x01dc, 0x01dd, 0x01df, 0x01f3, 0x01f4, 0x01f5, 0x01f7, 0x01f8, 0x0224, 0x0226, 0x025b, 0x0269, 0x026a];

    #[test]
    fn symbols_match_ordinals_and_are_unique() {
        let all = all();
        let mut seen = std::collections::HashSet::new();
        for e in &all {
            assert_eq!(e.symbol, format!("xboxkrnl_{:04x}", e.ordinal), "{}", e.name);
            assert!(seen.insert(e.ordinal), "ordinal {:#x} defined twice", e.ordinal);
        }
    }

    #[test]
    fn every_bootanim_import_is_provided() {
        let have: std::collections::HashSet<u32> = all().iter().map(|e| e.ordinal).collect();
        let missing: Vec<String> = BOOTANIM_IMPORTS.iter().filter(|o| !have.contains(o)).map(|o| format!("{o:#x}")).collect();
        assert!(missing.is_empty(), "missing exports: {missing:?}");
        assert_eq!(BOOTANIM_IMPORTS.len(), 104);
    }

    /// Every `xboxkrnl` function and variable Geometry Wars imports.
    #[test]
    #[ignore = "needs dumps/geometry-wars/extracted/default.xex"]
    fn every_geometry_wars_import_is_provided() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../dumps/geometry-wars/extracted/default.xex");
        let bytes = std::fs::read(path).unwrap();
        let x = xex::xex2::Xex::parse(&bytes).unwrap();
        let image = x.extract_image().unwrap();
        let base = x.image_base_address.unwrap();
        let lib = x.import_libraries.iter().find(|l| l.name == "xboxkrnl.exe").unwrap();
        // Each record is a variable slot (type 0) or a function thunk (type 1); a function has both.
        let records: Vec<(bool, u32)> = lib
            .records
            .iter()
            .map(|&a| {
                let w = u32::from_be_bytes(image[(a - base) as usize..][..4].try_into().unwrap());
                (w >> 24 == 1, w & 0xffff)
            })
            .collect();
        let functions: std::collections::BTreeSet<u32> = records.iter().filter(|r| r.0).map(|r| r.1).collect();
        crate::init().unwrap();
        let have: std::collections::HashSet<u32> = all().iter().map(|e| e.ordinal).collect();
        let missing: Vec<String> = records
            .iter()
            .filter(|&&(_, o)| if functions.contains(&o) { !have.contains(&o) } else { crate::vars::address(o).is_none() })
            .map(|r| format!("{:#x}", r.1))
            .collect();
        assert!(!functions.is_empty());
        assert!(missing.is_empty(), "missing imports: {missing:?}");
    }

    #[test]
    fn variables_are_provided() {
        crate::init().unwrap();
        for ord in [0x1b, 0x59, 0xad, 0x156, 0x158, 0x1be, 0x1bf, 0x1c0, 0x1c1, 0x266] {
            assert!(crate::vars::address(ord).is_some(), "variable {ord:#x}");
        }
    }
}
