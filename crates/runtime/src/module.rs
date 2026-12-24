//! Indirect call tables of the loaded modules (design spec section 6).

use crate::ctx::{PPCFunc, PPCFuncEntry};
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

struct Table {
    base: u32,
    slots: Vec<Option<PPCFunc>>,
}

/// Filled in order, never removed. Read without a lock: every indirect guest call looks here, and a shared lock made
/// the guest's threads contend on its counter.
static TABLES: [OnceLock<Table>; 64] = [const { OnceLock::new() }; 64];
static NATIVES: RwLock<Option<HashMap<u32, PPCFunc>>> = RwLock::new(None);

/// Registers one module: `table` is a zero-terminated `PPCFuncEntry` array; slots cover `[base, end)`.
///
/// # Safety
/// `table` must point to a valid array terminated by an entry with `addr == 0`, living as long as the process.
pub unsafe fn register_functions(base: u32, end: u32, table: *const PPCFuncEntry) -> usize {
    let mut slots: Vec<Option<PPCFunc>> = vec![None; ((end - base) / 4) as usize];
    let mut n = 0;
    let mut p = table;
    // SAFETY: guaranteed by the caller.
    unsafe {
        while (*p).addr != 0 {
            let a = (*p).addr;
            if a >= base && a < end {
                slots[((a - base) / 4) as usize] = (*p).func;
                n += 1;
            }
            p = p.add(1);
        }
    }
    let mut t = Table { base, slots };
    for cell in &TABLES {
        match cell.set(t) {
            Ok(()) => return n,
            Err(back) => t = back,
        }
    }
    panic!("too many function tables");
}

/// Registers a native function reachable through a guest address (fake code address).
pub fn register_native(addr: u32, f: PPCFunc) {
    NATIVES.write().unwrap().get_or_insert_with(HashMap::new).insert(addr, f);
}

/// The function behind a guest code address, from any module or the natives.
pub fn lookup(addr: u32) -> Option<PPCFunc> {
    for t in TABLES.iter().map_while(OnceLock::get) {
        if addr >= t.base && ((addr - t.base) / 4) < t.slots.len() as u32 && addr.is_multiple_of(4) {
            if let Some(f) = t.slots[((addr - t.base) / 4) as usize] {
                return Some(f);
            }
        }
    }
    NATIVES.read().unwrap().as_ref().and_then(|m| m.get(&addr).copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn f(_: *mut crate::ctx::PPCContext) {}

    #[test]
    fn lookup_registered_and_missing() {
        let table = [PPCFuncEntry { addr: 0x9000_0008, func: Some(f) }, PPCFuncEntry { addr: 0, func: None }];
        let n = unsafe { register_functions(0x9000_0000, 0x9000_0100, table.as_ptr()) };
        assert_eq!(n, 1);
        assert!(lookup(0x9000_0008).is_some());
        assert!(lookup(0x9000_000c).is_none());
        assert!(lookup(0x9000_0102).is_none());
        register_native(0x7F00_0000, f);
        assert!(lookup(0x7F00_0000).is_some());
    }
}
