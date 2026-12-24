//! Latched object headers (`docs/gpu-thread.md`): the header words of the objects an operation names, copied at the
//! call. The console turns them into fetch constants and register values as the call is made, so the guest may rewrite
//! a header as soon as it returns. `gpu-exec` puts the copies in its thread's table before it runs the operation, and
//! the `decode` readers look there first. Every other thread has an empty table and reads guest memory.

use crate::layout::{self, Layout};
use runtime::mem;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

/// What an object is read as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Vertex or index buffer: the two words of its fetch constant.
    Buffer,
    /// The six words of its fetch constant.
    Texture,
    /// Surface info, colour info, extra, size and format.
    Surface,
}

/// The header of one object, its words in the order of [`offsets`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub obj: u32,
    pub kind: Kind,
    pub words: [u32; 6],
}

/// The headers an operation names, shared by consecutive operations that name the same unchanged ones.
pub type Set = Arc<[Header]>;

/// Where each word of a header of `kind` is in the object (`None`: the build has no such word, it reads as 0).
fn offsets(l: &Layout, kind: Kind) -> [Option<u32>; 6] {
    match kind {
        Kind::Buffer => [Some(l.vb_address), Some(l.vb_size), None, None, None, None],
        Kind::Texture => std::array::from_fn(|i| Some(l.tex_fetch + 4 * i as u32)),
        Kind::Surface => [Some(l.surf_surface_info), Some(l.surf_color_info), l.surf_extra, Some(l.surf_size), l.surf_format, None],
    }
}

/// The bytes of the object that hold the words of a header of `kind`: offset and length.
fn span(l: &Layout, kind: Kind) -> (u32, usize) {
    let at = offsets(l, kind).into_iter().flatten();
    let first = at.clone().min().unwrap_or(0);
    (first, (at.max().unwrap_or(0) + 4 - first) as usize)
}

/// Multiplicative hash of the small keys of the table: thousands of lookups a frame.
#[derive(Default)]
struct Mix(u64);

impl Hasher for Mix {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|&b| self.write_u64(u64::from(b)));
    }
    fn write_u32(&mut self, v: u32) {
        self.write_u64(u64::from(v));
    }
    fn write_isize(&mut self, v: isize) {
        self.write_u64(v as u64);
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
}

#[derive(Default)]
struct Table {
    headers: HashMap<(u32, Kind), [u32; 6], BuildHasherDefault<Mix>>,
    /// The set put in last: the same one again changes nothing.
    last: Option<Set>,
}

thread_local! {
    static TABLE: RefCell<Table> = RefCell::default();
    /// The set this thread captured last.
    static CAPTURED: RefCell<Option<Set>> = const { RefCell::new(None) };
}

/// Puts the headers of an operation in the calling thread's table. The table keeps the last header of each object, for
/// later operations that reach it without naming it (the aliases of an earlier Resolve).
pub fn apply(set: &Set) {
    TABLE.with_borrow_mut(|t| {
        if t.last.as_ref().is_some_and(|l| Arc::ptr_eq(l, set)) {
            return;
        }
        for h in set.iter() {
            t.headers.insert((h.obj, h.kind), h.words);
        }
        t.last = Some(set.clone());
    });
}

/// The header of `obj` read as `kind`: the latched copy, else guest memory.
pub fn header(obj: u32, kind: Kind) -> [u32; 6] {
    let latched = TABLE.with_borrow(|t| if t.headers.is_empty() { None } else { t.headers.get(&(obj, kind)).copied() });
    latched.unwrap_or_else(|| offsets(layout::current(), kind).map(|o| o.map_or(0, |o| mem::r32(obj + o))))
}

/// Copies the headers of `objects` as they are now. A binding left over from a freed object may point anywhere: an
/// unmapped one is left out.
pub fn capture(objects: &[(u32, Kind)]) -> Set {
    let l = layout::current();
    let mut ranges = [(0u32, 0usize); 64];
    let mut spans = [(0u32, 0usize); 64];
    let n = objects.len().min(64);
    let mut total = 0;
    for (i, &(obj, kind)) in objects[..n].iter().enumerate() {
        spans[i] = span(l, kind);
        ranges[i] = (obj.wrapping_add(spans[i].0), spans[i].1);
        total += spans[i].1;
    }
    let mut bytes = [0u8; 64 * 32];
    let all = mem::try_read_ranges(&ranges[..n], &mut bytes[..total]);
    let mut set = [Header { obj: 0, kind: Kind::Buffer, words: [0; 6] }; 64];
    let (mut len, mut at) = (0, 0);
    for (i, &(obj, kind)) in objects[..n].iter().enumerate() {
        let (first, size) = spans[i];
        let here = at;
        at += size;
        // One of them is not mapped: find which by reading them one at a time.
        if !all && !mem::try_read_ranges(&ranges[i..=i], &mut bytes[here..at]) {
            continue;
        }
        let word = |o: u32| {
            let o = here + (o - first) as usize;
            u32::from_be_bytes(bytes[o..o + 4].try_into().unwrap())
        };
        set[len] = Header { obj, kind, words: offsets(l, kind).map(|o| o.map_or(0, word)) };
        len += 1;
    }
    CAPTURED.with_borrow_mut(|last| match last {
        Some(s) if s[..] == set[..len] => s.clone(),
        _ => last.insert(Set::from(&set[..len])).clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_follow_the_layout() {
        let l = &crate::d3d17559::LAYOUT;
        assert_eq!(span(l, Kind::Buffer), (24, 8));
        assert_eq!(span(l, Kind::Texture), (28, 24));
        assert_eq!(span(l, Kind::Surface), (24, 20));
        let l = &crate::d3d2135::LAYOUT;
        assert_eq!(span(l, Kind::Buffer), (12, 8));
        assert_eq!(span(l, Kind::Texture), (16, 24));
        assert_eq!(span(l, Kind::Surface), (24, 32));
    }

    /// The table is the thread's: a test thread has its own.
    #[test]
    fn a_latched_header_outlives_the_memory_it_was_read_from() {
        mem::init().unwrap();
        let obj = mem::sys_alloc(0x100, 0x1000);
        let at = obj + layout::current().tex_fetch;
        mem::w32(at, 7);
        let first = capture(&[(obj, Kind::Texture), (0x7C00_0000, Kind::Texture)]);
        assert_eq!(first.len(), 1, "the unmapped object is left out");
        assert!(Arc::ptr_eq(&first, &capture(&[(obj, Kind::Texture)])), "an unchanged set is shared");
        mem::w32(at, 9);
        assert_eq!(header(obj, Kind::Texture)[0], 9, "nothing latched on this thread yet");
        apply(&first);
        assert_eq!(header(obj, Kind::Texture)[0], 7);
        let second = capture(&[(obj, Kind::Texture)]);
        assert!(!Arc::ptr_eq(&first, &second));
        apply(&second);
        assert_eq!(header(obj, Kind::Texture)[0], 9);
        apply(&first);
        assert_eq!(header(obj, Kind::Texture)[0], 7);
        // Another kind of the same address is not in the table.
        mem::w32(obj + layout::current().vb_address, 3);
        assert_eq!(header(obj, Kind::Buffer)[0], 3);
    }
}
