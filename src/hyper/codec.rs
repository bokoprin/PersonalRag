use super::{HyperError, Result};

// ---------------------------------------------------------------------------
// Fast CRC64-ECMA & Hashing
// ---------------------------------------------------------------------------

pub(super) fn crc64_ecma(bytes: &[u8]) -> u64 {
    const POLY: u64 = 0xC96C_5795_D787_0F42;
    static TABLE: std::sync::OnceLock<[u64; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0_u64; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u64;
            for _ in 0..8 {
                if (c & 1) != 0 {
                    c = (c >> 1) ^ POLY;
                } else {
                    c >>= 1;
                }
            }
            *slot = c;
        }
        t
    });
    let mut crc = !0_u64;
    for &b in bytes {
        crc = table[((crc as u8) ^ b) as usize] ^ (crc >> 8);
    }
    !crc
}

#[inline]
pub(super) fn bloom_pair(tagged: u64, mask: u64) -> (u64, u64) {
    let h = tagged.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (h & mask, (h >> 32) & mask)
}

#[inline]
pub(super) fn k2(a: u8, b: u8) -> usize {
    ((a as usize) << 8) | (b as usize)
}

#[inline]
pub(super) fn k3(a: u8, b: u8, c: u8) -> u32 {
    ((a as u32) << 16) | ((b as u32) << 8) | (c as u32)
}

#[inline]
pub(super) fn pack_anchor_key(_kind: u64, gram: u64) -> u64 {
    (gram & 0x00FF_FFFF) << 40
}

#[inline]
pub(super) fn anchor_key_of(entry: u64) -> u64 {
    entry & 0xFFFF_FF00_0000_0000
}

// ---------------------------------------------------------------------------
// Varint helpers
// ---------------------------------------------------------------------------

#[inline]
pub(super) fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub(super) fn read_varint(data: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut result = 0_u64;
    let mut shift = 0_u32;
    loop {
        if *cursor >= data.len() {
            return Err(HyperError::InvalidFormat("truncated varint"));
        }
        let b = data[*cursor];
        *cursor += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 64 {
            return Err(HyperError::InvalidFormat("varint overflow"));
        }
    }
}

#[inline]
pub(super) fn read_u16_le(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(data[off..off + 2].try_into().unwrap())
}

#[inline]
pub(super) fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
}

#[inline]
pub(super) fn read_u64_le(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
}

// ---------------------------------------------------------------------------
