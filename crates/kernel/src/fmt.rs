//! `printf`-style formatting of guest strings with PowerPC argument conventions.

use runtime::{mem, PPCContext};

/// Where the variadic arguments come from.
pub enum Args<'a> {
    /// Direct call: integers in `r<first>..r10`, then 8-byte stack slots from `r1 + 0x54`;
    /// doubles in `f1..f13`.
    Regs { c: &'a PPCContext, next_gpr: usize, next_fpr: usize, stack_slot: u32 },
    /// A `va_list`: consecutive 8-byte big-endian slots.
    VaList { ptr: u32 },
}

impl Args<'_> {
    pub fn regs(c: &PPCContext, first_gpr: usize) -> Args<'_> {
        Args::Regs { c, next_gpr: first_gpr, next_fpr: 1, stack_slot: 0 }
    }

    fn next_u64(&mut self) -> u64 {
        match self {
            Args::Regs { c, next_gpr, stack_slot, .. } => {
                if *next_gpr <= 10 {
                    *next_gpr += 1;
                    c.r[*next_gpr - 1]
                } else {
                    let a = c.r[1] as u32 + 0x54 + *stack_slot * 8;
                    *stack_slot += 1;
                    mem::r64(a)
                }
            }
            Args::VaList { ptr } => {
                let v = mem::r64(*ptr);
                *ptr += 8;
                v
            }
        }
    }

    fn next_f64(&mut self) -> f64 {
        match self {
            Args::Regs { c, next_fpr, .. } if *next_fpr <= 13 => {
                *next_fpr += 1;
                c.f[*next_fpr - 1]
            }
            _ => f64::from_bits(self.next_u64()),
        }
    }
}

/// Formats `fmt` (a guest C string) with `args`.
pub fn format(fmt: &str, args: &mut Args) -> Vec<u8> {
    let units: Vec<u16> = fmt.bytes().map(u16::from).collect();
    format_units(&units, args, false).into_iter().map(|u| u as u8).collect()
}

/// Formats a wide format string (the `_snwprintf` family: `%s` takes a wide string, `%S`/`%hs` a narrow one).
pub fn format_wide(fmt: &[u16], args: &mut Args) -> Vec<u16> {
    format_units(fmt, args, true)
}

/// Reads a guest wide string (big-endian units) up to its terminator.
pub fn read_wstr(ea: u32) -> Vec<u16> {
    (0..).map(|i| mem::r16(ea + i * 2)).take_while(|&u| u != 0).collect()
}

/// Reads a guest wide string with a format of at most `max` units (unbounded: `usize::MAX`).
fn read_units(ea: u32, wide: bool, max: usize) -> Vec<u16> {
    let mut v = Vec::new();
    while v.len() < max {
        let u = if wide { mem::r16(ea + v.len() as u32 * 2) } else { u16::from(mem::r8(ea + v.len() as u32)) };
        if u == 0 {
            break;
        }
        v.push(u);
    }
    v
}

/// Pads `s` to the width of a `%[flags][width][.prec]` spec (`-` left-justifies; precision cuts the text).
fn pad(spec: &str, mut s: Vec<u16>) -> Vec<u16> {
    let body = &spec[1..];
    let flags = body.trim_start_matches(|c| "-+ #0".contains(c));
    let left = body[..body.len() - flags.len()].contains('-');
    let (w, p) = flags.split_once('.').unwrap_or((flags, ""));
    if !p.is_empty() || flags.contains('.') {
        s.truncate(p.parse().unwrap_or(0));
    }
    let width: usize = w.parse().unwrap_or(0);
    let fill = vec![u16::from(b' '); width.saturating_sub(s.len())];
    if left {
        s.extend(fill);
        s
    } else {
        [fill, s].concat()
    }
}

fn format_units(b: &[u16], args: &mut Args, wide_mode: bool) -> Vec<u16> {
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let is = |i: usize, ch: u8| at(i) == u16::from(ch);
    let mut out: Vec<u16> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != u16::from(b'%') {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if is(i, b'%') {
            out.push(u16::from(b'%'));
            i += 1;
            continue;
        }
        let mut spec = String::from("%");
        while i < b.len() && b[i] < 128 && b"-+ #0".contains(&(b[i] as u8)) {
            spec.push(b[i] as u8 as char);
            i += 1;
        }
        for _ in 0..2 {
            if is(i, b'*') {
                spec.push_str(&(args.next_u64() as i32).to_string());
                i += 1;
            }
            while i < b.len() && (u16::from(b'0')..=u16::from(b'9')).contains(&b[i]) {
                spec.push(b[i] as u8 as char);
                i += 1;
            }
            if is(i, b'.') {
                spec.push('.');
                i += 1;
            } else {
                break;
            }
        }
        let mut wide = false;
        let mut long = false;
        let (mut has_h, mut has_l) = (false, false);
        while i < b.len() && b[i] < 128 && b"hlLqjztwI".contains(&(b[i] as u8)) {
            match b[i] as u8 {
                b'l' if long => wide = true,
                b'l' => {
                    long = true;
                    has_l = true;
                }
                b'w' => has_l = true,
                b'h' => has_h = true,
                b'q' | b'j' | b'L' => wide = true,
                _ => {}
            }
            i += 1;
        }
        if i < b.len() && !has_l && at(i - 1) == u16::from(b'I') && is(i, b'6') && is(i + 1, b'4') {
            wide = true;
            i += 2;
        }
        if i >= b.len() {
            out.extend_from_slice(&b[start..]);
            break;
        }
        let conv = if b[i] < 128 { b[i] as u8 } else { 0 };
        i += 1;
        // Width of the argument of `%s`/`%c`: explicit prefix, else the case of the conversion decides.
        let arg_wide = if has_l {
            true
        } else if has_h {
            false
        } else if conv.is_ascii_uppercase() {
            !wide_mode
        } else {
            wide_mode
        };
        match conv {
            b'd' | b'i' => {
                let v = args.next_u64();
                let v = if wide { v as i64 } else { v as i32 as i64 };
                out.extend(c_format(&format!("{spec}lld"), |buf, f| unsafe { libc::snprintf(buf.0, buf.1, f, v as libc::c_longlong) }).into_iter().map(u16::from));
            }
            b'u' | b'x' | b'X' | b'o' => {
                let v = args.next_u64();
                let v = if wide { v } else { v as u32 as u64 };
                out.extend(c_format(&format!("{spec}ll{}", conv as char), |buf, f| unsafe { libc::snprintf(buf.0, buf.1, f, v as libc::c_ulonglong) }).into_iter().map(u16::from));
            }
            b'p' => {
                let v = args.next_u64() as u32;
                out.extend(format!("{v:08X}").bytes().map(u16::from));
            }
            b'c' | b'C' => {
                let v = args.next_u64();
                out.extend(pad(&spec, vec![if arg_wide { v as u16 } else { v as u8 as u16 }]));
            }
            b's' | b'S' => {
                let p = args.next_u64() as u32;
                let prec = spec.split_once('.').map_or(usize::MAX, |(_, p)| p.trim_start_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(0));
                let s: Vec<u16> = if p == 0 { "(null)".bytes().map(u16::from).collect() } else { read_units(p, arg_wide, prec) };
                out.extend(pad(&spec, s));
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                let v = args.next_f64();
                out.extend(c_format(&format!("{spec}{}", conv as char), |buf, f| unsafe { libc::snprintf(buf.0, buf.1, f, v) }).into_iter().map(u16::from));
            }
            _ => out.extend_from_slice(&b[start..i]),
        }
    }
    out
}

fn c_format(spec: &str, f: impl Fn((*mut libc::c_char, usize), *const libc::c_char) -> libc::c_int) -> Vec<u8> {
    let cspec = std::ffi::CString::new(spec).unwrap();
    let mut buf = vec![0u8; 512];
    let n = f((buf.as_mut_ptr().cast(), buf.len()), cspec.as_ptr()).max(0) as usize;
    buf.truncate(n.min(511));
    buf
}

/// Writes `data` as a C string into `buf` of `cap` bytes; returns the C `snprintf` result
/// (`-1` when truncated, as the 360 `_snprintf`/`_vsnprintf` do).
pub fn store(buf: u32, cap: u32, data: &[u8], truncate_is_error: bool) -> i32 {
    let n = data.len();
    if cap == 0 {
        return if truncate_is_error { -1 } else { n as i32 };
    }
    let k = n.min(cap as usize - 1);
    mem::write_bytes(buf, &data[..k]);
    mem::w8(buf + k as u32, 0);
    if n >= cap as usize && truncate_is_error {
        -1
    } else {
        n as i32
    }
}

/// Writes wide `data` into `buf` of `cap` units the way `_snwprintf` does: a terminator only when there is room
/// for it, `-1` when the text does not fit. `cap == None` is the unbounded `swprintf`.
pub fn store_wide(buf: u32, cap: Option<u32>, data: &[u16]) -> i32 {
    let n = data.len();
    let k = cap.map_or(n, |c| n.min(c as usize));
    for (i, &u) in data[..k].iter().enumerate() {
        mem::w16(buf + i as u32 * 2, u);
    }
    if cap.is_none_or(|c| n < c as usize) {
        mem::w16(buf + k as u32 * 2, 0);
    }
    if cap.is_some_and(|c| n > c as usize) {
        -1
    } else {
        n as i32
    }
}

crate::exports! { EXPORTS;
    0x013d, xboxkrnl_013d, "_snwprintf", |c| {
        let s = format_wide(&read_wstr(c.arg(5)), &mut Args::regs(c, 6));
        let r = store_wide(c.arg(3), Some(c.arg(4)), &s);
        c.ret(r as u32);
    };
    0x013e, xboxkrnl_013e, "swprintf", |c| {
        let s = format_wide(&read_wstr(c.arg(4)), &mut Args::regs(c, 5));
        let r = store_wide(c.arg(3), None, &s);
        c.ret(r as u32);
    };
    0x014e, xboxkrnl_014e, "vsprintf", |c| {
        let s = format(&mem::cstr(c.arg(4)), &mut Args::VaList { ptr: c.arg(5) });
        let r = store(c.arg(3), u32::MAX, &s, false);
        c.ret(r as u32);
    };
    0x014f, xboxkrnl_014f, "_vscwprintf", |c| {
        let s = format_wide(&read_wstr(c.arg(3)), &mut Args::VaList { ptr: c.arg(4) });
        c.ret(s.len() as u32);
    };
    0x0150, xboxkrnl_0150, "_vsnwprintf", |c| {
        let s = format_wide(&read_wstr(c.arg(5)), &mut Args::VaList { ptr: c.arg(6) });
        let r = store_wide(c.arg(3), Some(c.arg(4)), &s);
        c.ret(r as u32);
    };
    0x0151, xboxkrnl_0151, "vswprintf", |c| {
        let s = format_wide(&read_wstr(c.arg(4)), &mut Args::VaList { ptr: c.arg(5) });
        let r = store_wide(c.arg(3), None, &s);
        c.ret(r as u32);
    };
    // RtlMultiByteToUnicodeN(dst, dst_bytes, written*, src, src_bytes): code page 1252 = Latin-1.
    0x0133, xboxkrnl_0133, "RtlMultiByteToUnicodeN", |c| {
        let n = c.arg(7).min(c.arg(4) / 2);
        for i in 0..n {
            mem::w16(c.arg(3) + i * 2, u16::from(mem::r8(c.arg(6) + i)));
        }
        if c.arg(5) != 0 {
            mem::w32(c.arg(5), n * 2);
        }
        c.ret(0);
    };
    // RtlUnicodeToMultiByteN(dst, dst_bytes, written*, src, src_bytes): what does not fit in a byte becomes '?'.
    0x0143, xboxkrnl_0143, "RtlUnicodeToMultiByteN", |c| {
        let n = c.arg(4).min(c.arg(7) / 2);
        for i in 0..n {
            let u = mem::r16(c.arg(6) + i * 2);
            mem::w8(c.arg(3) + i, if u < 256 { u as u8 } else { b'?' });
        }
        if c.arg(5) != 0 {
            mem::w32(c.arg(5), n);
        }
        c.ret(0);
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_ints_strings_floats() {
        mem::init().unwrap();
        let s = mem::sys_alloc(32, 8);
        mem::write_bytes(s, b"abc\0");
        let mut c = PPCContext::new();
        c.r[5] = (-5i32) as u32 as u64;
        c.r[6] = 255;
        c.r[7] = s as u64;
        c.r[8] = 0x1_0000_0001;
        c.f[1] = 1.5;
        let out = format("%d|%04x|%s|%llu|%.2f|%%|%5d", &mut Args::regs(&c, 5), );
        assert_eq!(String::from_utf8(out).unwrap(), "-5|00ff|abc|4294967297|1.50|%|    0");
    }

    #[test]
    fn va_list_and_store() {
        mem::init().unwrap();
        let va = mem::sys_alloc(16, 8);
        mem::w64(va, 42);
        mem::w64(va + 8, 7);
        let out = format("%i-%u", &mut Args::VaList { ptr: va });
        assert_eq!(out, b"42-7");
        let buf = mem::sys_alloc(8, 8);
        assert_eq!(store(buf, 4, b"hello", true), -1);
        assert_eq!(mem::cstr(buf), "hel");
        assert_eq!(store(buf, 8, b"hi", true), 2);
    }

    fn wstr(s: &str) -> u32 {
        let p = mem::sys_alloc(256, 8);
        for (i, u) in s.encode_utf16().chain([0]).enumerate() {
            mem::w16(p + i as u32 * 2, u);
        }
        p
    }

    fn w(s: &[u16]) -> String {
        String::from_utf16(s).unwrap()
    }

    #[test]
    fn wide_string_semantics() {
        mem::init().unwrap();
        let narrow = mem::sys_alloc(16, 8);
        mem::write_bytes(narrow, b"nar\0");
        let wide = wstr("wid");
        let mut c = PPCContext::new();
        c.r[5] = u64::from(wide);
        c.r[6] = u64::from(narrow);
        c.r[7] = u64::from(narrow);
        c.r[8] = u64::from(wide);
        c.r[9] = 7;
        c.r[10] = u64::from(b'x');
        let f = read_wstr(wstr("%s|%S|%hs|%ls|%d|%c|%5s|%-5s|%.2s"));
        c.r[3] = 0;
        let mut a = Args::regs(&c, 5);
        // r5..r10 hold six arguments; the rest go to the stack: check the first six.
        let out = format_wide(&f[..f.len() - 14], &mut a);
        assert_eq!(w(&out), "wid|nar|nar|wid|7|x");
        // narrow family: %s narrow, %ws/%ls wide, %S wide
        let mut c = PPCContext::new();
        c.r[4] = u64::from(narrow);
        c.r[5] = u64::from(wide);
        c.r[6] = u64::from(wide);
        let out = format("%s %S %ls|%6s|%-6s|%.1s", &mut Args::regs(&c, 4));
        assert_eq!(String::from_utf8(out).unwrap()[..11].to_string(), "nar wid wid");
    }

    #[test]
    fn padding_and_store_wide() {
        mem::init().unwrap();
        let va = mem::sys_alloc(32, 8);
        let s = wstr("ab");
        mem::w64(va, u64::from(s));
        mem::w64(va + 8, u64::from(s));
        mem::w64(va + 16, 5);
        let f = read_wstr(wstr("[%4s][%-4s][%03d]"));
        let out = format_wide(&f, &mut Args::VaList { ptr: va });
        assert_eq!(w(&out), "[  ab][ab  ][005]");
        let buf = mem::sys_alloc(32, 8);
        let data: Vec<u16> = "hello".encode_utf16().collect();
        mem::fill(buf, 0xAA, 32);
        // exact fit: no terminator, count returned
        assert_eq!(store_wide(buf, Some(5), &data), 5);
        assert_eq!(mem::r16(buf + 10), 0xAAAA);
        // truncation: -1, no terminator
        assert_eq!(store_wide(buf, Some(3), &data), -1);
        assert_eq!(read_units(buf, true, 3).len(), 3);
        // room: terminator
        assert_eq!(store_wide(buf, Some(8), &data), 5);
        assert_eq!(w(&read_wstr(buf)), "hello");
        assert_eq!(store_wide(buf, None, &data[..2]), 2);
        assert_eq!(w(&read_wstr(buf)), "he");
    }
}
