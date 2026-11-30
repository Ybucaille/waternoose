//! `XeCrypt*`: SHA-1 (on the console's own state layout), HMAC-SHA1, MD5, SHA-2, RC4, DES, 3DES, AES and the
//! big-number RSA entry points. Contexts that the console keeps in the caller's buffers keep their layout when the
//! guest may copy them (SHA-1); for the rest the buffer only holds what the primitive needs, since the guest treats
//! the states as opaque. `XeKeys*` are not here: there is no keyvault, they fail.

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use hmac::{Hmac, Mac};
use md5::Md5;
use num_bigint::BigUint;
use runtime::mem;
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::collections::HashMap;
use std::sync::Mutex;

// ---- SHA-1 on XECRYPT_SHA_STATE: count u32 (bytes hashed), state[5] u32, buffer[64] (all big endian, 0x5C bytes)

const SHA1_IV: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];

#[allow(clippy::needless_range_loop)]
fn sha1_compress(h: &mut [u32; 5], block: &[u8]) {
    let mut w = [0u32; 80];
    for i in 0..16 {
        w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *h;
    for (i, wi) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
            _ => (b ^ c ^ d, 0xCA62_C1D6u32),
        };
        let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = t;
    }
    for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
        *x = x.wrapping_add(y);
    }
}

pub fn sha_init(st: u32) {
    mem::fill(st, 0, 0x5C);
    for (i, v) in SHA1_IV.iter().enumerate() {
        mem::w32(st + 4 + 4 * i as u32, *v);
    }
}

pub fn sha_update(st: u32, data: &[u8]) {
    let mut h = [0u32; 5];
    for (i, x) in h.iter_mut().enumerate() {
        *x = mem::r32(st + 4 + 4 * i as u32);
    }
    let mut count = mem::r32(st);
    let mut buf = mem::read_bytes(st + 0x18, 64);
    for &b in data {
        buf[(count % 64) as usize] = b;
        count = count.wrapping_add(1);
        if count.is_multiple_of(64) {
            sha1_compress(&mut h, &buf);
        }
    }
    mem::w32(st, count);
    for (i, x) in h.iter().enumerate() {
        mem::w32(st + 4 + 4 * i as u32, *x);
    }
    mem::write_bytes(st + 0x18, &buf);
}

pub fn sha_final(st: u32) -> [u8; 20] {
    let count = mem::r32(st);
    let bits = u64::from(count) * 8;
    let pad = 1 + ((119 - (count % 64)) % 64);
    let mut tail = vec![0u8; pad as usize + 8];
    tail[0] = 0x80;
    tail[pad as usize..].copy_from_slice(&bits.to_be_bytes());
    sha_update(st, &tail);
    let mut out = [0u8; 20];
    for i in 0..5 {
        out[i * 4..i * 4 + 4].copy_from_slice(&mem::r32(st + 4 + 4 * i as u32).to_be_bytes());
    }
    out
}

/// Rotate-sum checksum over big-endian qwords: 256-bit state kept as four u64.
fn rotsum(sum: &mut [u64; 4], data: &[u8]) {
    for q in data.as_chunks::<8>().0 {
        let v = u64::from_be_bytes(*q);
        sum[1] = sum[1].wrapping_add(v);
        sum[3] = sum[3].wrapping_sub(v);
        if sum[1] < v {
            sum[0] = sum[0].wrapping_add(1);
        }
        if sum[3] > v {
            sum[2] = sum[2].wrapping_sub(1);
        }
        sum[1] = sum[1].rotate_left(29);
        sum[3] = sum[3].rotate_left(31);
    }
}

/// `XeCryptRotSumSha`: SHA-1 over the rotate-sum, both inputs, then the inverted rotate-sum.
fn rotsum_sha(a: &[u8], b: &[u8]) -> [u8; 20] {
    let mut s = [0u64; 4];
    rotsum(&mut s, a);
    rotsum(&mut s, b);
    let enc = |s: &[u64; 4]| -> Vec<u8> { s.iter().flat_map(|v| v.to_be_bytes()).collect() };
    let fwd = enc(&s);
    let inv = enc(&s.map(|v| !v));
    sha1_of(&[&fwd, &fwd, a, b, &inv, &inv])
}

fn sha1_of(parts: &[&[u8]]) -> [u8; 20] {
    let st = mem::sys_alloc(0x5C, 4);
    sha_init(st);
    parts.iter().for_each(|p| sha_update(st, p));
    sha_final(st)
}

// ---- HMAC-SHA1: XECRYPT_HMACSHA_STATE = inner SHA state then outer SHA state (0xB8 bytes)

pub fn hmac_init(st: u32, key: &[u8]) {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..20].copy_from_slice(&sha1_of(&[key]));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    sha_init(st);
    sha_init(st + 0x5C);
    sha_update(st, &k.map(|b| b ^ 0x36));
    sha_update(st + 0x5C, &k.map(|b| b ^ 0x5C));
}

pub fn hmac_final(st: u32) -> [u8; 20] {
    let inner = sha_final(st);
    sha_update(st + 0x5C, &inner);
    sha_final(st + 0x5C)
}

pub fn hmac_sha(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    let st = mem::sys_alloc(0xB8, 4);
    hmac_init(st, key);
    parts.iter().for_each(|p| sha_update(st, p));
    hmac_final(st)
}

// ---- RC4: state = i, j, s[256] (258 bytes)

pub fn rc4_key(st: u32, key: &[u8]) {
    let mut s: Vec<u8> = (0..=255).collect();
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len().max(1)]);
        s.swap(i, j as usize);
    }
    mem::w8(st, 0);
    mem::w8(st + 1, 0);
    mem::write_bytes(st + 2, &s);
}

pub fn rc4_crypt(st: u32, data: &mut [u8]) {
    let (mut i, mut j) = (mem::r8(st), mem::r8(st + 1));
    let mut s = mem::read_bytes(st + 2, 256);
    for b in data.iter_mut() {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        *b ^= s[s[i as usize].wrapping_add(s[j as usize]) as usize];
    }
    mem::w8(st, i);
    mem::w8(st + 1, j);
    mem::write_bytes(st + 2, &s);
}

// ---- block ciphers: the state holds the raw key (DES 8 bytes, 3DES 24, AES 16 / 24 / 32 with its length in front)

/// Sets the odd parity bit of every key byte.
pub fn des_parity(key: &mut [u8]) {
    for b in key {
        let v = *b & 0xFE;
        *b = v | u8::from(v.count_ones() % 2 == 0);
    }
}

fn des_cipher(st: u32, triple: bool) -> Box<dyn BlockCipherDyn> {
    if triple {
        Box::new(des::TdesEde3::new(GenericArray::from_slice(&mem::read_bytes(st, 24))))
    } else {
        Box::new(des::Des::new(GenericArray::from_slice(&mem::read_bytes(st, 8))))
    }
}

fn aes_cipher(st: u32) -> Box<dyn BlockCipherDyn> {
    let len = mem::r32(st) as usize;
    let key = mem::read_bytes(st + 4, len);
    match len {
        16 => Box::new(aes::Aes128::new(GenericArray::from_slice(&key))),
        24 => Box::new(aes::Aes192::new(GenericArray::from_slice(&key))),
        _ => Box::new(aes::Aes256::new(GenericArray::from_slice(&key))),
    }
}

pub fn aes_key(st: u32, key: &[u8]) {
    mem::w32(st, key.len() as u32);
    mem::write_bytes(st + 4, key);
}

/// A block cipher with 8 or 16 byte blocks, as the guest's ECB and CBC entry points need it.
pub trait BlockCipherDyn {
    fn block(&self) -> usize;
    fn enc(&self, b: &mut [u8]);
    fn dec(&self, b: &mut [u8]);
}

impl<T: BlockEncrypt + BlockDecrypt> BlockCipherDyn for T {
    fn block(&self) -> usize {
        <T as aes::cipher::BlockSizeUser>::block_size()
    }
    fn enc(&self, b: &mut [u8]) {
        self.encrypt_block(GenericArray::from_mut_slice(b));
    }
    fn dec(&self, b: &mut [u8]) {
        self.decrypt_block(GenericArray::from_mut_slice(b));
    }
}

pub fn ecb(c: &dyn BlockCipherDyn, data: &mut [u8], encrypt: bool) {
    for b in data.chunks_exact_mut(c.block()) {
        if encrypt { c.enc(b) } else { c.dec(b) }
    }
}

/// CBC over `data`; returns the chaining value for the caller's `iv` update.
pub fn cbc(c: &dyn BlockCipherDyn, data: &mut [u8], iv: &mut [u8], encrypt: bool) {
    let n = c.block();
    for b in data.chunks_exact_mut(n) {
        if encrypt {
            b.iter_mut().zip(iv.iter()).for_each(|(x, y)| *x ^= y);
            c.enc(b);
            iv.copy_from_slice(b);
        } else {
            let saved = b.to_vec();
            c.dec(b);
            b.iter_mut().zip(iv.iter()).for_each(|(x, y)| *x ^= y);
            iv.copy_from_slice(&saved);
        }
    }
}

// ---- MD5 and SHA-2: the guest state is only a key into this table (the guest never looks inside)

enum Hasher {
    Md5(Md5),
    HmacMd5(Hmac<Md5>),
    Sha256(Sha256),
    Sha384(Sha384),
    Sha512(Sha512),
}

static HASHERS: Mutex<Option<HashMap<u32, Hasher>>> = Mutex::new(None);

fn with_hashers<R>(f: impl FnOnce(&mut HashMap<u32, Hasher>) -> R) -> R {
    f(HASHERS.lock().unwrap().get_or_insert_with(HashMap::new))
}

fn hash_init(st: u32, h: Hasher) {
    mem::fill(st, 0, 4);
    with_hashers(|m| m.insert(st, h));
}

fn hash_update(st: u32, data: &[u8]) {
    with_hashers(|m| match m.get_mut(&st) {
        Some(Hasher::Md5(h)) => Digest::update(h, data),
        Some(Hasher::HmacMd5(h)) => h.update(data),
        Some(Hasher::Sha256(h)) => Digest::update(h, data),
        Some(Hasher::Sha384(h)) => Digest::update(h, data),
        Some(Hasher::Sha512(h)) => Digest::update(h, data),
        None => eprintln!("[xecrypt] update of a hash state {st:#x} that was never initialised"),
    });
}

fn hash_final(st: u32) -> Vec<u8> {
    with_hashers(|m| match m.remove(&st) {
        Some(Hasher::Md5(h)) => h.finalize().to_vec(),
        Some(Hasher::HmacMd5(h)) => h.finalize().into_bytes().to_vec(),
        Some(Hasher::Sha256(h)) => h.finalize().to_vec(),
        Some(Hasher::Sha384(h)) => h.finalize().to_vec(),
        Some(Hasher::Sha512(h)) => h.finalize().to_vec(),
        None => vec![0; 16],
    })
}

pub fn md5_of(parts: &[&[u8]]) -> Vec<u8> {
    let mut h = Md5::new();
    parts.iter().for_each(|p| Digest::update(&mut h, p));
    h.finalize().to_vec()
}

pub fn hmac_md5(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut m = <Hmac<Md5> as Mac>::new_from_slice(key).unwrap();
    parts.iter().for_each(|p| m.update(p));
    m.finalize().into_bytes().to_vec()
}

// ---- RSA over "Ne" big numbers: qwords least significant first, each qword in the guest's (big endian) order.
// XECRYPT_RSA header: cqw u32, public exponent u32, reserved u64, then the modulus (cqw qwords).

#[allow(clippy::chunks_exact_to_as_chunks)]
pub fn bn_from_ne(bytes: &[u8]) -> BigUint {
    let mut be = Vec::with_capacity(bytes.len());
    for q in bytes.chunks_exact(8).rev() {
        be.extend_from_slice(q);
    }
    BigUint::from_bytes_be(&be)
}

#[allow(clippy::chunks_exact_to_as_chunks)]
pub fn bn_to_ne(v: &BigUint, qwords: usize) -> Vec<u8> {
    let be = v.to_bytes_be();
    let mut padded = vec![0u8; qwords * 8];
    let n = be.len().min(padded.len());
    padded[qwords * 8 - n..].copy_from_slice(&be[be.len() - n..]);
    let mut out = Vec::with_capacity(qwords * 8);
    for q in padded.chunks_exact(8).rev() {
        out.extend_from_slice(q);
    }
    out
}

/// XeCryptBnQwNeRsaPubCrypt(in, out, key): out = in ^ e mod n.
pub fn rsa_pub_crypt(input: u32, output: u32, key: u32) -> u32 {
    let cqw = mem::r32(key) as usize;
    if cqw == 0 || cqw > 64 {
        return 0;
    }
    let e = BigUint::from(mem::r32(key + 4));
    let n = bn_from_ne(&mem::read_bytes(key + 0x10, cqw * 8));
    let m = bn_from_ne(&mem::read_bytes(input, cqw * 8));
    if n.bits() == 0 {
        return 0;
    }
    mem::write_bytes(output, &bn_to_ne(&m.modpow(&e, &n), cqw));
    1
}

// ---- exports

fn bytes(p: u32, n: u32) -> Vec<u8> {
    if p == 0 { Vec::new() } else { mem::read_bytes(p, n as usize) }
}

fn put(out: u32, outlen: u32, digest: &[u8]) {
    if out != 0 {
        mem::write_bytes(out, &digest[..digest.len().min(outlen as usize)]);
    }
}

/// Stack argument `n` (9 and up) of a call: 8-byte slots from `r1 + 0x54`.
fn stack_arg(c: &runtime::PPCContext, n: u32) -> u32 {
    mem::r32(c.r[1] as u32 + 0x54 + (n - 9) * 8)
}

crate::exports! { EXPORTS;
    0x018f, xboxkrnl_018f, "XeCryptShaInit", |c| sha_init(c.arg(3));
    0x0190, xboxkrnl_0190, "XeCryptShaUpdate", |c| sha_update(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x0191, xboxkrnl_0191, "XeCryptShaFinal", |c| { let d = sha_final(c.arg(3)); put(c.arg(4), c.arg(5), &d) };
    0x018e, xboxkrnl_018e, "XeCryptRotSumSha", |c| {
        let (a, b) = (bytes(c.arg(3), c.arg(4)), bytes(c.arg(5), c.arg(6)));
        let h = rotsum_sha(&a, &b);
        put(c.arg(7), c.arg(8), &h);
    };
    // Key 0x39 is the public key that signs the `xttf` fonts; the console's key is not available, so a
    // zeroed blob is returned and `XeCryptBnQwBeSigVerify` accepts every signature.
    0x0244, xboxkrnl_0244, "XeKeysGetKey", |c| {
        c.r[3] = if c.arg(3) == 0x39 && mem::r32(c.arg(5)) >= 0x110 {
            mem::fill(c.arg(4), 0, 0x110);
            mem::w32(c.arg(5), 0x110);
            0
        } else {
            0xC000_0001
        };
    };
    0x0192, xboxkrnl_0192, "XeCryptSha", |c| {
        let (a, b, d) = (bytes(c.arg(3), c.arg(4)), bytes(c.arg(5), c.arg(6)), bytes(c.arg(7), c.arg(8)));
        let h = sha1_of(&[&a, &b, &d]);
        put(c.arg(9), c.arg(10), &h);
    };
    0x017f, xboxkrnl_017f, "XeCryptHmacShaInit", |c| hmac_init(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x0180, xboxkrnl_0180, "XeCryptHmacShaUpdate", |c| sha_update(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x0181, xboxkrnl_0181, "XeCryptHmacShaFinal", |c| { let d = hmac_final(c.arg(3)); put(c.arg(4), c.arg(5), &d) };
    0x0182, xboxkrnl_0182, "XeCryptHmacSha", |c| {
        let key = bytes(c.arg(3), c.arg(4));
        let (a, b, d) = (bytes(c.arg(5), c.arg(6)), bytes(c.arg(7), c.arg(8)), bytes(c.arg(9), c.arg(10)));
        let h = hmac_sha(&key, &[&a, &b, &d]);
        put(stack_arg(c, 11), stack_arg(c, 12), &h);
    };
    0x0183, xboxkrnl_0183, "XeCryptHmacShaVerify", |c| {
        let key = bytes(c.arg(3), c.arg(4));
        let (a, b, d) = (bytes(c.arg(5), c.arg(6)), bytes(c.arg(7), c.arg(8)), bytes(c.arg(9), c.arg(10)));
        let h = hmac_sha(&key, &[&a, &b, &d]);
        let (want, n) = (stack_arg(c, 11), stack_arg(c, 12).min(20));
        c.ret(u32::from(bytes(want, n) == h[..n as usize]));
    };
    0x0184, xboxkrnl_0184, "XeCryptMd5Init", |c| hash_init(c.arg(3), Hasher::Md5(Md5::new()));
    0x0185, xboxkrnl_0185, "XeCryptMd5Update", |c| hash_update(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x0186, xboxkrnl_0186, "XeCryptMd5Final", |c| { let d = hash_final(c.arg(3)); put(c.arg(4), c.arg(5), &d) };
    0x0187, xboxkrnl_0187, "XeCryptMd5", |c| {
        let (a, b, d) = (bytes(c.arg(3), c.arg(4)), bytes(c.arg(5), c.arg(6)), bytes(c.arg(7), c.arg(8)));
        put(c.arg(9), c.arg(10), &md5_of(&[&a, &b, &d]));
    };
    0x017e, xboxkrnl_017e, "XeCryptHmacMd5", |c| {
        let key = bytes(c.arg(3), c.arg(4));
        let (a, b, d) = (bytes(c.arg(5), c.arg(6)), bytes(c.arg(7), c.arg(8)), bytes(c.arg(9), c.arg(10)));
        put(stack_arg(c, 11), stack_arg(c, 12), &hmac_md5(&key, &[&a, &b, &d]));
    };
    0x017b, xboxkrnl_017b, "XeCryptHmacMd5Init", |c| {
        let key = bytes(c.arg(4), c.arg(5));
        hash_init(c.arg(3), Hasher::HmacMd5(<Hmac<Md5> as Mac>::new_from_slice(&key).unwrap()));
    };
    0x017c, xboxkrnl_017c, "XeCryptHmacMd5Update", |c| hash_update(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x017d, xboxkrnl_017d, "XeCryptHmacMd5Final", |c| { let d = hash_final(c.arg(3)); put(c.arg(4), c.arg(5), &d) };
    0x0310, xboxkrnl_0310, "XeCryptSha256Init", |c| hash_init(c.arg(3), Hasher::Sha256(Sha256::new()));
    0x0311, xboxkrnl_0311, "XeCryptSha256Update", |c| hash_update(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x0312, xboxkrnl_0312, "XeCryptSha256Final", |c| { let d = hash_final(c.arg(3)); put(c.arg(4), c.arg(5), &d) };
    0x0314, xboxkrnl_0314, "XeCryptSha384Init", |c| hash_init(c.arg(3), Hasher::Sha384(Sha384::new()));
    0x0315, xboxkrnl_0315, "XeCryptSha384Update", |c| hash_update(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x0318, xboxkrnl_0318, "XeCryptSha384Final", |c| { let d = hash_final(c.arg(3)); put(c.arg(4), c.arg(5), &d) };
    0x031f, xboxkrnl_031f, "XeCryptSha512Init", |c| hash_init(c.arg(3), Hasher::Sha512(Sha512::new()));
    0x0323, xboxkrnl_0323, "XeCryptSha512Update", |c| hash_update(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x0324, xboxkrnl_0324, "XeCryptSha512Final", |c| { let d = hash_final(c.arg(3)); put(c.arg(4), c.arg(5), &d) };
    0x018b, xboxkrnl_018b, "XeCryptRc4Key", |c| rc4_key(c.arg(3), &bytes(c.arg(4), c.arg(5)));
    0x018c, xboxkrnl_018c, "XeCryptRc4Ecb", |c| {
        let mut d = bytes(c.arg(4), c.arg(5));
        rc4_crypt(c.arg(3), &mut d);
        if c.arg(4) != 0 { mem::write_bytes(c.arg(4), &d) }
    };
    0x018d, xboxkrnl_018d, "XeCryptRc4", |c| {
        // XeCryptRc4(key, key_size, data, data_size): one shot, in place.
        let st = mem::sys_alloc(0x102, 4);
        rc4_key(st, &bytes(c.arg(3), c.arg(4)));
        let mut d = bytes(c.arg(5), c.arg(6));
        rc4_crypt(st, &mut d);
        if c.arg(5) != 0 { mem::write_bytes(c.arg(5), &d) }
    };
    0x0174, xboxkrnl_0174, "XeCryptDesParity", |c| {
        let mut k = bytes(c.arg(3), c.arg(4));
        des_parity(&mut k);
        mem::write_bytes(c.arg(3), &k);
    };
    0x0175, xboxkrnl_0175, "XeCryptDesKey", |c| mem::write_bytes(c.arg(3), &bytes(c.arg(4), 8));
    0x0176, xboxkrnl_0176, "XeCryptDesEcb", |c| {
        let mut d = bytes(c.arg(4), 8);
        ecb(&*des_cipher(c.arg(3), false), &mut d, c.arg(6) != 0);
        mem::write_bytes(c.arg(5), &d);
    };
    0x0177, xboxkrnl_0177, "XeCryptDesCbc", |c| {
        let mut d = bytes(c.arg(4), c.arg(6));
        let mut iv = bytes(c.arg(7), 8);
        cbc(&*des_cipher(c.arg(3), false), &mut d, &mut iv, c.arg(8) != 0);
        mem::write_bytes(c.arg(5), &d);
    };
    0x0178, xboxkrnl_0178, "XeCryptDes3Key", |c| mem::write_bytes(c.arg(3), &bytes(c.arg(4), 24));
    0x0179, xboxkrnl_0179, "XeCryptDes3Ecb", |c| {
        let mut d = bytes(c.arg(4), 8);
        ecb(&*des_cipher(c.arg(3), true), &mut d, c.arg(6) != 0);
        mem::write_bytes(c.arg(5), &d);
    };
    0x017a, xboxkrnl_017a, "XeCryptDes3Cbc", |c| {
        let mut d = bytes(c.arg(4), c.arg(6));
        let mut iv = bytes(c.arg(7), 8);
        cbc(&*des_cipher(c.arg(3), true), &mut d, &mut iv, c.arg(8) != 0);
        mem::write_bytes(c.arg(5), &d);
    };
    0x0159, xboxkrnl_0159, "XeCryptAesKey", |c| aes_key(c.arg(3), &bytes(c.arg(4), 16));
    0x015a, xboxkrnl_015a, "XeCryptAesEcb", |c| {
        let mut d = bytes(c.arg(4), 16);
        ecb(&*aes_cipher(c.arg(3)), &mut d, c.arg(6) != 0);
        mem::write_bytes(c.arg(5), &d);
    };
    0x015b, xboxkrnl_015b, "XeCryptAesCbc", |c| {
        let mut d = bytes(c.arg(4), c.arg(6));
        let mut iv = bytes(c.arg(7), 16);
        cbc(&*aes_cipher(c.arg(3)), &mut d, &mut iv, c.arg(8) != 0);
        mem::write_bytes(c.arg(5), &d);
        mem::write_bytes(c.arg(7), &iv);
    };
    0x016d, xboxkrnl_016d, "XeCryptBnQwNeRsaPubCrypt", |c| { let r = rsa_pub_crypt(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x016e, xboxkrnl_016e, "XeCryptBnQw_Copy", |c| { let d = bytes(c.arg(3), c.arg(5) * 8); mem::write_bytes(c.arg(4), &d) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
    }

    fn setup() {
        mem::init().unwrap();
    }

    #[test]
    fn sha1_vectors() {
        setup();
        assert_eq!(hex(&sha1_of(&[b"abc"])), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(&sha1_of(&[b""])), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        // Split across calls and a block boundary.
        let long: Vec<u8> = (0..200u32).map(|i| i as u8).collect();
        let whole = sha1_of(&[&long]);
        assert_eq!(whole, sha1_of(&[&long[..63], &long[63..130], &long[130..]]));
        assert_eq!(hex(&sha1_of(&[b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"])), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
    }

    #[test]
    fn hmac_sha1_vectors() {
        setup();
        // RFC 2202 cases 1 and 6 (key longer than the block).
        assert_eq!(hex(&hmac_sha(&[0x0b; 20], &[b"Hi There"])), "b617318655057264e28bc0b6fb378c8ef146be00");
        assert_eq!(
            hex(&hmac_sha(&[0xaa; 80], &[b"Test Using Larger Than Block-Size Key - Hash Key First"])),
            "aa4ae5e15272d00e95705637ce8a3b55ed402112"
        );
    }

    #[test]
    fn md5_and_sha2_vectors() {
        setup();
        assert_eq!(hex(&md5_of(&[b"abc"])), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(&hmac_md5(&[0x0b; 16], &[b"Hi There"])), "9294727a3638bb1c13f48ef8158bfc9d");
        let st = mem::sys_alloc(0x80, 4);
        hash_init(st, Hasher::Sha256(Sha256::new()));
        hash_update(st, b"abc");
        assert_eq!(hex(&hash_final(st)), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        hash_init(st, Hasher::Sha512(Sha512::new()));
        hash_update(st, b"abc");
        assert!(hex(&hash_final(st)).starts_with("ddaf35a193617aba"));
    }

    #[test]
    fn rc4_vector() {
        setup();
        let st = mem::sys_alloc(0x102, 4);
        rc4_key(st, b"Key");
        let mut d = b"Plaintext".to_vec();
        rc4_crypt(st, &mut d);
        assert_eq!(hex(&d), "bbf316e8d940af0ad3");
    }

    #[test]
    fn des_and_3des_vectors() {
        setup();
        // Classic DES example (Stallings): key 133457799BBCDFF1, plaintext 0123456789ABCDEF.
        let st = mem::sys_alloc(0x180, 4);
        mem::write_bytes(st, &unhex("133457799bbcdff1"));
        let mut b = unhex("0123456789abcdef");
        ecb(&*des_cipher(st, false), &mut b, true);
        assert_eq!(hex(&b), "85e813540f0ab405");
        ecb(&*des_cipher(st, false), &mut b, false);
        assert_eq!(hex(&b), "0123456789abcdef");
        // 3DES with k1 = k2 = k3 is single DES.
        let mut k = unhex("133457799bbcdff1");
        k.extend(unhex("133457799bbcdff1"));
        k.extend(unhex("133457799bbcdff1"));
        mem::write_bytes(st, &k);
        let mut b = unhex("0123456789abcdef");
        ecb(&*des_cipher(st, true), &mut b, true);
        assert_eq!(hex(&b), "85e813540f0ab405");
        // CBC round trip.
        let mut data = vec![7u8; 24];
        let (mut iv1, mut iv2) = (vec![1u8; 8], vec![1u8; 8]);
        cbc(&*des_cipher(st, true), &mut data, &mut iv1, true);
        cbc(&*des_cipher(st, true), &mut data, &mut iv2, false);
        assert_eq!(data, vec![7u8; 24]);
        let mut p = unhex("0123456789abcdef");
        des_parity(&mut p);
        assert_eq!(hex(&p), "0123456789abcdef"); // already odd parity
        let mut p = [0u8, 1];
        des_parity(&mut p);
        assert_eq!(p, [1, 1]);
    }

    #[test]
    fn aes_vectors() {
        setup();
        // FIPS-197 appendix C.1.
        let st = mem::sys_alloc(0x200, 4);
        aes_key(st, &unhex("000102030405060708090a0b0c0d0e0f"));
        let mut b = unhex("00112233445566778899aabbccddeeff");
        ecb(&*aes_cipher(st), &mut b, true);
        assert_eq!(hex(&b), "69c4e0d86a7b0430d8cdb78070b4c55a");
        ecb(&*aes_cipher(st), &mut b, false);
        assert_eq!(hex(&b), "00112233445566778899aabbccddeeff");
        // NIST SP 800-38A F.2.1, first CBC block.
        aes_key(st, &unhex("2b7e151628aed2a6abf7158809cf4f3c"));
        let mut iv = unhex("000102030405060708090a0b0c0d0e0f");
        let mut blk = unhex("6bc1bee22e409f96e93d7e117393172a");
        cbc(&*aes_cipher(st), &mut blk, &mut iv, true);
        assert_eq!(hex(&blk), "7649abac8119b246cee98e9b12e9197d");
    }

    #[test]
    fn rsa_public_operation() {
        setup();
        // n = 3233 (61 * 53), e = 17: 65 -> 2790.
        let key = mem::sys_alloc(0x20, 8);
        mem::w32(key, 1);
        mem::w32(key + 4, 17);
        mem::w64(key + 0x10, 3233);
        let (i, o) = (mem::sys_alloc(8, 8), mem::sys_alloc(8, 8));
        mem::w64(i, 65);
        assert_eq!(rsa_pub_crypt(i, o, key), 1);
        assert_eq!(mem::r64(o), 2790);
        // Two qwords: the value 2^64 + 5 survives the Ne round trip.
        let v = (BigUint::from(1u8) << 64) + BigUint::from(5u8);
        assert_eq!(bn_from_ne(&bn_to_ne(&v, 2)), v);
    }
}
