//! Pure-Rust zero-dependency cryptographic & hashing utilities matching Node's
//! `node:crypto` (SHA-256, HMAC-SHA256, HKDF-SHA256), `xxh64.mjs` (XXH64),
//! and arbitrary-precision unsigned arithmetic for 8-round Feistel Base62 IDs.

/// FIPS 180-4 SHA-256 initial hash values.
const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// FIPS 180-4 SHA-256 round constants.
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_H0;
    let bit_len = (data.len() as u64).wrapping_mul(8);

    let mut chunks = data.chunks_exact(64);
    for block in chunks.by_ref() {
        sha256_compress(&mut state, block);
    }

    let rem = chunks.remainder();
    let mut padded = [0u8; 128];
    padded[..rem.len()].copy_from_slice(rem);
    padded[rem.len()] = 0x80;
    let total_len = if rem.len() + 1 + 8 <= 64 { 64 } else { 128 };
    padded[total_len - 8..total_len].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut state, &padded[..64]);
    if total_len == 128 {
        sha256_compress(&mut state, &padded[64..128]);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    for byte in k_block {
        inner.push(byte ^ 0x36);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha256(&inner);

    let mut outer = [0u8; 96];
    for (i, byte) in k_block.iter().enumerate() {
        outer[i] = byte ^ 0x5c;
    }
    outer[64..96].copy_from_slice(&inner_hash);
    sha256(&outer)
}

/// RFC 5869 HKDF-SHA256 producing 32 bytes (matches `crypto.hkdfSync('sha256', ikm, salt, info, 32)`).
pub(crate) fn hkdf_sha256_32(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let actual_salt = if salt.is_empty() {
        &[0u8; 32][..]
    } else {
        salt
    };
    let prk = hmac_sha256(actual_salt, ikm);
    let mut t1_input = Vec::with_capacity(info.len() + 1);
    t1_input.extend_from_slice(info);
    t1_input.push(1);
    hmac_sha256(&prk, &t1_input)
}

pub(crate) fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// XXH64 matching `src/lib/identity/xxh64.mjs` and Python `xxhash.xxh64(data, seed=...).intdigest()`.
const PRIME64_1: u64 = 0x9e3779b185ebca87;
const PRIME64_2: u64 = 0xc2b2ae3d27d4eb4f;
const PRIME64_3: u64 = 0x165667b19e3779f9;
const PRIME64_4: u64 = 0x85ebca77c2b2ae63;
const PRIME64_5: u64 = 0x27d4eb2f165667c5;

#[inline]
fn xxh64_round(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}

#[inline]
fn xxh64_merge_round(acc: u64, val: u64) -> u64 {
    (acc ^ xxh64_round(0, val))
        .wrapping_mul(PRIME64_1)
        .wrapping_add(PRIME64_4)
}

#[inline]
fn read_u64_le(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ])
}

#[inline]
fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

/// Streaming XXH64 hasher producing bit-identical results to [`xxh64`] with zero copies.
pub(crate) struct Xxh64Hasher {
    seed: u64,
    total_len: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    v4: u64,
    mem: [u8; 32],
    mem_len: usize,
}

impl Xxh64Hasher {
    #[inline]
    pub(crate) fn new(seed: u64) -> Self {
        Self {
            seed,
            total_len: 0,
            v1: seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2),
            v2: seed.wrapping_add(PRIME64_2),
            v3: seed,
            v4: seed.wrapping_sub(PRIME64_1),
            mem: [0u8; 32],
            mem_len: 0,
        }
    }

    #[inline]
    pub(crate) fn update(&mut self, mut buf: &[u8]) {
        if buf.is_empty() {
            return;
        }
        self.total_len = self.total_len.wrapping_add(buf.len() as u64);

        if self.mem_len + buf.len() < 32 {
            self.mem[self.mem_len..self.mem_len + buf.len()].copy_from_slice(buf);
            self.mem_len += buf.len();
            return;
        }

        if self.mem_len > 0 {
            let fill = 32 - self.mem_len;
            self.mem[self.mem_len..32].copy_from_slice(&buf[..fill]);
            self.v1 = xxh64_round(self.v1, read_u64_le(&self.mem, 0));
            self.v2 = xxh64_round(self.v2, read_u64_le(&self.mem, 8));
            self.v3 = xxh64_round(self.v3, read_u64_le(&self.mem, 16));
            self.v4 = xxh64_round(self.v4, read_u64_le(&self.mem, 24));
            buf = &buf[fill..];
            self.mem_len = 0;
        }

        let mut p = 0usize;
        while p + 32 <= buf.len() {
            self.v1 = xxh64_round(self.v1, read_u64_le(buf, p));
            self.v2 = xxh64_round(self.v2, read_u64_le(buf, p + 8));
            self.v3 = xxh64_round(self.v3, read_u64_le(buf, p + 16));
            self.v4 = xxh64_round(self.v4, read_u64_le(buf, p + 24));
            p += 32;
        }

        if p < buf.len() {
            let rem = buf.len() - p;
            self.mem[..rem].copy_from_slice(&buf[p..]);
            self.mem_len = rem;
        }
    }

    #[inline]
    pub(crate) fn finish(&self) -> u64 {
        let mut h64 = if self.total_len >= 32 {
            let mut h = self
                .v1
                .rotate_left(1)
                .wrapping_add(self.v2.rotate_left(7))
                .wrapping_add(self.v3.rotate_left(12))
                .wrapping_add(self.v4.rotate_left(18));
            h = xxh64_merge_round(h, self.v1);
            h = xxh64_merge_round(h, self.v2);
            h = xxh64_merge_round(h, self.v3);
            xxh64_merge_round(h, self.v4)
        } else {
            self.seed.wrapping_add(PRIME64_5)
        };

        h64 = h64.wrapping_add(self.total_len);

        let buf = &self.mem[..self.mem_len];
        let mut p = 0usize;
        while p + 8 <= buf.len() {
            let k1 = xxh64_round(0, read_u64_le(buf, p));
            h64 ^= k1;
            h64 = h64
                .rotate_left(27)
                .wrapping_mul(PRIME64_1)
                .wrapping_add(PRIME64_4);
            p += 8;
        }
        if p + 4 <= buf.len() {
            h64 ^= (read_u32_le(buf, p) as u64).wrapping_mul(PRIME64_1);
            h64 = h64
                .rotate_left(23)
                .wrapping_mul(PRIME64_2)
                .wrapping_add(PRIME64_3);
            p += 4;
        }
        while p < buf.len() {
            h64 ^= (buf[p] as u64).wrapping_mul(PRIME64_5);
            h64 = h64.rotate_left(11).wrapping_mul(PRIME64_1);
            p += 1;
        }

        h64 ^= h64 >> 33;
        h64 = h64.wrapping_mul(PRIME64_2);
        h64 ^= h64 >> 29;
        h64 = h64.wrapping_mul(PRIME64_3);
        h64 ^= h64 >> 32;
        h64
    }
}

pub(crate) fn xxh64(buf: &[u8], seed: u64) -> u64 {
    let len = buf.len();
    let mut p = 0usize;
    let mut h64: u64;

    if len >= 32 {
        let mut v1 = seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2);
        let mut v2 = seed.wrapping_add(PRIME64_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME64_1);
        let limit = len - 32;
        while p <= limit {
            v1 = xxh64_round(v1, read_u64_le(buf, p));
            v2 = xxh64_round(v2, read_u64_le(buf, p + 8));
            v3 = xxh64_round(v3, read_u64_le(buf, p + 16));
            v4 = xxh64_round(v4, read_u64_le(buf, p + 24));
            p += 32;
        }
        h64 = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        h64 = xxh64_merge_round(h64, v1);
        h64 = xxh64_merge_round(h64, v2);
        h64 = xxh64_merge_round(h64, v3);
        h64 = xxh64_merge_round(h64, v4);
    } else {
        h64 = seed.wrapping_add(PRIME64_5);
    }

    h64 = h64.wrapping_add(len as u64);

    while p + 8 <= len {
        let k1 = xxh64_round(0, read_u64_le(buf, p));
        h64 ^= k1;
        h64 = h64
            .rotate_left(27)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
        p += 8;
    }

    if p + 4 <= len {
        h64 ^= (read_u32_le(buf, p) as u64).wrapping_mul(PRIME64_1);
        h64 = h64
            .rotate_left(23)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
        p += 4;
    }

    while p < len {
        h64 ^= (buf[p] as u64).wrapping_mul(PRIME64_5);
        h64 = h64.rotate_left(11).wrapping_mul(PRIME64_1);
        p += 1;
    }

    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(PRIME64_2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(PRIME64_3);
    h64 ^= h64 >> 32;
    h64
}

/// Minimal arbitrary-precision unsigned integer (little-endian `u32` limbs)
/// for exact `BigInt` parity on long fallback tool IDs in `tool-id-mapping`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BigUint {
    limbs: Vec<u32>,
}

impl BigUint {
    pub(crate) fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    pub(crate) fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else if v <= u32::MAX as u64 {
            Self {
                limbs: vec![v as u32],
            }
        } else {
            Self {
                limbs: vec![v as u32, (v >> 32) as u32],
            }
        }
    }

    pub(crate) fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut out = Self::zero();
        for &b in bytes {
            out.mul_add_u32(256, b as u32);
        }
        out
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    pub(crate) fn mul_add_u32(&mut self, mul: u32, add: u32) {
        let mut carry = add as u64;
        for limb in &mut self.limbs {
            let prod = (*limb as u64) * (mul as u64) + carry;
            *limb = prod as u32;
            carry = prod >> 32;
        }
        if carry > 0 {
            self.limbs.push(carry as u32);
        }
        self.trim();
    }

    pub(crate) fn div_rem_u32(&self, divisor: u32) -> (Self, u32) {
        debug_assert!(divisor > 0);
        let mut q = vec![0u32; self.limbs.len()];
        let mut rem = 0u64;
        for i in (0..self.limbs.len()).rev() {
            let cur = (rem << 32) | (self.limbs[i] as u64);
            q[i] = (cur / divisor as u64) as u32;
            rem = cur % divisor as u64;
        }
        let mut out = Self { limbs: q };
        out.trim();
        (out, rem as u32)
    }

    pub(crate) fn pow_u32(base: u32, exp: usize) -> Self {
        let mut out = Self::from_u64(1);
        for _ in 0..exp {
            out.mul_add_u32(base, 0);
        }
        out
    }

    pub(crate) fn cmp_val(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match self.limbs.len().cmp(&other.limbs.len()) {
            Ordering::Equal => {
                for i in (0..self.limbs.len()).rev() {
                    match self.limbs[i].cmp(&other.limbs[i]) {
                        Ordering::Equal => continue,
                        ord => return ord,
                    }
                }
                Ordering::Equal
            }
            ord => ord,
        }
    }

    pub(crate) fn add(&self, other: &Self) -> Self {
        let n = self.limbs.len().max(other.limbs.len());
        let mut limbs = Vec::with_capacity(n + 1);
        let mut carry = 0u64;
        for i in 0..n {
            let a = self.limbs.get(i).copied().unwrap_or(0) as u64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as u64;
            let sum = a + b + carry;
            limbs.push(sum as u32);
            carry = sum >> 32;
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
        let mut out = Self { limbs };
        out.trim();
        out
    }

    /// Assumes `self >= other`.
    pub(crate) fn sub_checked(&self, other: &Self) -> Self {
        let mut limbs = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0i64;
        for i in 0..self.limbs.len() {
            let a = self.limbs[i] as i64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as i64;
            let mut diff = a - b - borrow;
            if diff < 0 {
                diff += 1i64 << 32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            limbs.push(diff as u32);
        }
        let mut out = Self { limbs };
        out.trim();
        out
    }

    pub(crate) fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut limbs = vec![0u32; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &b) in other.limbs.iter().enumerate() {
                let prod = (a as u64) * (b as u64) + (limbs[i + j] as u64) + carry;
                limbs[i + j] = prod as u32;
                carry = prod >> 32;
            }
            limbs[i + other.limbs.len()] = carry as u32;
        }
        let mut out = Self { limbs };
        out.trim();
        out
    }

    fn shl1_add_bit(&mut self, bit: u32) {
        let mut carry = bit & 1;
        for limb in &mut self.limbs {
            let next_carry = *limb >> 31;
            *limb = (*limb << 1) | carry;
            carry = next_carry;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
    }

    fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 32 + (32 - top.leading_zeros() as usize),
        }
    }

    fn bit(&self, idx: usize) -> u32 {
        let limb_idx = idx / 32;
        let bit_idx = idx % 32;
        self.limbs.get(limb_idx).map_or(0, |&v| (v >> bit_idx) & 1)
    }

    pub(crate) fn rem(&self, modulus: &Self) -> Self {
        debug_assert!(!modulus.is_zero());
        if self.cmp_val(modulus) == std::cmp::Ordering::Less {
            return self.clone();
        }
        let mut rem = Self::zero();
        for bit_idx in (0..self.bit_len()).rev() {
            rem.shl1_add_bit(self.bit(bit_idx));
            if rem.cmp_val(modulus) != std::cmp::Ordering::Less {
                rem = rem.sub_checked(modulus);
            }
        }
        rem
    }

    pub(crate) fn add_mod(&self, other: &Self, modulus: &Self) -> Self {
        self.add(other).rem(modulus)
    }

    pub(crate) fn sub_mod(&self, other: &Self, modulus: &Self) -> Self {
        let a = self.rem(modulus);
        let b = other.rem(modulus);
        if a.cmp_val(&b) != std::cmp::Ordering::Less {
            a.sub_checked(&b)
        } else {
            a.add(modulus).sub_checked(&b)
        }
    }

    pub(crate) fn to_lower_hex(&self) -> String {
        if self.is_zero() {
            return "0".to_owned();
        }
        let mut out = String::with_capacity(self.limbs.len() * 8);
        let last = self.limbs.len() - 1;
        out.push_str(&format!("{:x}", self.limbs[last]));
        for i in (0..last).rev() {
            out.push_str(&format!("{:08x}", self.limbs[i]));
        }
        out
    }

    pub(crate) fn to_u64_lossy(&self) -> u64 {
        let lo = self.limbs.first().copied().unwrap_or(0) as u64;
        let hi = self.limbs.get(1).copied().unwrap_or(0) as u64;
        lo | (hi << 32)
    }
}
