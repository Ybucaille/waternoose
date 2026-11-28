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
    let b = fmt.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'%' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if b.get(i) == Some(&b'%') {
            out.push(b'%');
            i += 1;
            continue;
        }
        let mut spec = String::from("%");
        while i < b.len() && b"-+ #0".contains(&b[i]) {
            spec.push(b[i] as char);
            i += 1;
        }
        for _ in 0..2 {
            if b.get(i) == Some(&b'*') {
                spec.push_str(&(args.next_u64() as i32).to_string());
                i += 1;
            }
            while i < b.len() && b[i].is_ascii_digit() {
                spec.push(b[i] as char);
                i += 1;
            }
            if b.get(i) == Some(&b'.') {
                spec.push('.');
                i += 1;
            } else {
                break;
            }
        }
        let mut wide = false;
        let mut long = false;
        while i < b.len() && b"hlLqjzt".contains(&b[i]) {
            match b[i] {
                b'l' if long => wide = true,
                b'l' => long = true,
                b'q' | b'j' | b'L' => wide = true,
                _ => {}
            }
            i += 1;
        }
        let Some(&conv) = b.get(i) else {
            out.extend_from_slice(&b[start..]);
            break;
        };
        i += 1;
        match conv {
            b'd' | b'i' => {
                let v = args.next_u64();
                let v = if wide { v as i64 } else { v as i32 as i64 };
                out.extend(c_format(&format!("{spec}lld"), |buf, f| unsafe { libc::snprintf(buf.0, buf.1, f, v as libc::c_longlong) }));
            }
            b'u' | b'x' | b'X' | b'o' => {
                let v = args.next_u64();
                let v = if wide { v } else { v as u32 as u64 };
                out.extend(c_format(&format!("{spec}ll{}", conv as char), |buf, f| unsafe { libc::snprintf(buf.0, buf.1, f, v as libc::c_ulonglong) }));
            }
            b'p' => {
                let v = args.next_u64() as u32;
                out.extend(format!("{v:08X}").bytes());
            }
            b'c' => out.push(args.next_u64() as u8),
            b's' => {
                let p = args.next_u64() as u32;
                let s = if p == 0 { "(null)".to_string() } else { mem::cstr(p) };
                let cs = std::ffi::CString::new(s.replace('\0', "")).unwrap();
                out.extend(c_format(&format!("{spec}s"), |buf, f| unsafe { libc::snprintf(buf.0, buf.1, f, cs.as_ptr()) }));
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                let v = args.next_f64();
                out.extend(c_format(&format!("{spec}{}", conv as char), |buf, f| unsafe { libc::snprintf(buf.0, buf.1, f, v) }));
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
}
