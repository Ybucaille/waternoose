//! The console configuration store behind `ExGetXConfigSetting`, `ExSetXConfigSetting` and
//! `ExReadModifyWriteXConfigSettingUlong`.
//!
//! A real console keeps these settings in its NAND; we keep them in memory, seeded with the defaults of a console
//! that has been set up (English, USA, 720p, first-time setup done, no profile, offline) and written back to a host
//! file (`$XDG_DATA_HOME/waternoose/xconfig.bin`, created on the first change) so that what the dashboard stores
//! survives a restart. `WN_XCONFIG_FRESH=1` ignores the file and starts a never-configured console (first-boot setup);
//! nothing is persisted then. `WN_XCONFIG_PATH` overrides the file location.
//!
//! Categories and settings follow the public layout (Xenia `xconfig.h`, the Free60 wiki).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_INVALID_PARAMETER_1: u32 = 0xC000_00EF;
pub const STATUS_INVALID_PARAMETER_2: u32 = 0xC000_00F0;
pub const STATUS_BUFFER_TOO_SMALL: u32 = 0xC000_0023;

pub const CAT_SECURED: u16 = 2;
pub const CAT_USER: u16 = 3;



/// Retail flags (user category, setting 0xC). No bit of this word means "first-time setup done": setting 0x40 makes
/// dash exit at once (xam clears it when the language is 0, dash reads it as a debug/dev switch), 0x8000 sends dash
/// down another path that faults, and 0x1 to 0x4000 otherwise change nothing observable. A normal console is 0.
pub const RETAIL_DEFAULT: u32 = 0;

/// Biggest value a setting can hold (the machine account is 0x1ec bytes).
const MAX_LEN: usize = 0x400;

/// Defaults: `(category, setting, big-endian bytes)`.
fn defaults(fresh: bool) -> Vec<((u16, u16), Vec<u8>)> {
    let u32b = |v: u32| v.to_be_bytes().to_vec();
    let mut v: Vec<((u16, u16), Vec<u8>)> = vec![
        ((CAT_SECURED, 2), u32b(0x0000_1000)),        // AV region: USA / Canada
        ((CAT_SECURED, 3), vec![0x00, 0xFF]),         // game region: all
        ((CAT_SECURED, 4), vec![0x00, 0x01]),         // DVD region 1
        ((CAT_USER, 9), u32b(if fresh { 0 } else { 1 })), // language: English (0 = not chosen yet)
        ((CAT_USER, 0xA), u32b(0x0004_0000)),         // video flags: 16:9
        ((CAT_USER, 0xB), u32b(0)),                   // audio flags
        ((CAT_USER, 0xC), u32b(RETAIL_DEFAULT)),
        ((CAT_USER, 0xE), vec![103]),                 // country: USA
        ((CAT_USER, 0xF), vec![0]),                   // parental control flags: off
    ];
    // Time zone bias, standard and daylight names and dates, biases (time zone UTC, no DST rule).
    v.push(((CAT_USER, 1), u32b(0)));
    v.push(((CAT_USER, 2), vec![0; 4]));
    v.push(((CAT_USER, 3), vec![0; 4]));
    v.push(((CAT_USER, 4), u32b(0)));
    v.push(((CAT_USER, 5), u32b(0)));
    v.push(((CAT_USER, 6), u32b(0)));
    v.push(((CAT_USER, 7), u32b(0)));
    v
}

/// The settings of the console.
pub struct Store {
    map: BTreeMap<(u16, u16), Vec<u8>>,
    path: Option<PathBuf>,
}

impl Store {
    /// A store with the defaults and no file behind it.
    pub fn in_memory(fresh: bool) -> Store {
        Store { map: defaults(fresh).into_iter().collect(), path: None }
    }

    /// A store backed by `path`: the defaults, overridden by what the file holds (if it exists).
    pub fn open(path: &Path) -> Store {
        let mut s = Store::in_memory(false);
        if let Ok(bytes) = std::fs::read(path) {
            s.load(&bytes);
        }
        s.path = Some(path.to_path_buf());
        s
    }

    /// File layout: records `category u16, setting u16, length u16, bytes`, all little-endian, until the end.
    fn load(&mut self, mut b: &[u8]) {
        while b.len() >= 6 {
            let key = (u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]]));
            let len = u16::from_le_bytes([b[4], b[5]]) as usize;
            if b.len() < 6 + len {
                break;
            }
            self.map.insert(key, b[6..6 + len].to_vec());
            b = &b[6 + len..];
        }
    }

    fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (&(c, s), v) in &self.map {
            out.extend_from_slice(&c.to_le_bytes());
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&(v.len() as u16).to_le_bytes());
            out.extend_from_slice(v);
        }
        out
    }

    fn save(&self) {
        let Some(p) = &self.path else { return };
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, self.serialize()).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }

    /// The stored value, or the status for a setting the console does not have.
    pub fn get(&self, category: u16, setting: u16) -> Result<&[u8], u32> {
        match self.map.get(&(category, setting)) {
            Some(v) => Ok(v),
            None if category == CAT_SECURED || category == CAT_USER => Err(STATUS_INVALID_PARAMETER_2),
            None => Err(STATUS_INVALID_PARAMETER_1),
        }
    }

    /// Replaces a value (any category and setting; the length is the caller's) and persists.
    pub fn set(&mut self, category: u16, setting: u16, value: &[u8]) -> u32 {
        if value.len() > MAX_LEN {
            return STATUS_BUFFER_TOO_SMALL;
        }
        self.map.insert((category, setting), value.to_vec());
        self.save();
        STATUS_SUCCESS
    }

    /// `new = (old & and_mask) | or_mask` on a 32-bit value (a missing one counts as 0); returns the old value.
    /// xam calls it as `(3, 0xC, ~0x40, 0)` to clear a flag, which fixes the argument order.
    pub fn read_modify_write(&mut self, category: u16, setting: u16, and_mask: u32, or_mask: u32) -> u32 {
        let old = self.map.get(&(category, setting)).map_or(0, |v| {
            let mut b = [0u8; 4];
            let n = v.len().min(4);
            b[4 - n..].copy_from_slice(&v[..n]);
            u32::from_be_bytes(b)
        });
        self.set(category, setting, &((old & and_mask) | or_mask).to_be_bytes());
        old
    }
}

/// `$XDG_DATA_HOME/waternoose/xconfig.bin` (or `~/.local/share/...`).
fn default_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("WN_XCONFIG_PATH") {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))?;
    Some(base.join("waternoose/xconfig.bin"))
}

fn open_global() -> Store {
    if std::env::var_os("WN_XCONFIG_FRESH").is_some_and(|v| v != "0") {
        return Store::in_memory(true);
    }
    if cfg!(test) && std::env::var_os("WN_XCONFIG_PATH").is_none() {
        return Store::in_memory(false);
    }
    match default_path() {
        Some(p) => Store::open(&p),
        None => Store::in_memory(false),
    }
}

static STORE: std::sync::Mutex<Option<Store>> = std::sync::Mutex::new(None);

/// Runs `f` on the process-wide store, opening it on first use.
pub fn with<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut g = STORE.lock().unwrap();
    f(g.get_or_insert_with(open_global))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_a_configured_console() {
        let s = Store::in_memory(false);
        assert_eq!(s.get(3, 9).unwrap(), &[0, 0, 0, 1]);
        assert_eq!(s.get(3, 0xE).unwrap(), &[103]);
        assert_eq!(s.get(3, 0xC).unwrap(), &RETAIL_DEFAULT.to_be_bytes());
                assert_eq!(s.get(3, 0x77), Err(STATUS_INVALID_PARAMETER_2));
        assert_eq!(s.get(9, 1), Err(STATUS_INVALID_PARAMETER_1));
    }

    #[test]
    fn set_read_modify_write_and_persistence() {
        let dir = std::env::temp_dir().join(format!("wn-xconfig-{}", std::process::id()));
        let path = dir.join("sub/xconfig.bin");
        let mut s = Store::open(&path);
        assert!(!path.exists());
        assert_eq!(s.set(3, 9, &[0, 0, 0, 5]), 0);
        assert_eq!(s.set(3, 0xC, &[0, 0, 0, 0x40]), 0);
        assert_eq!(s.set(7, 2, &[0x12, 0x34]), 0);
        assert_eq!(s.read_modify_write(3, 0xC, !0x40, 0x8000_0000), 0x40);
        let t = Store::open(&path);
        assert_eq!(t.get(3, 9).unwrap(), &[0, 0, 0, 5]);
        assert_eq!(t.get(7, 2).unwrap(), &[0x12, 0x34]);
        assert_eq!(t.get(3, 0xC).unwrap(), &0x8000_0000u32.to_be_bytes());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
