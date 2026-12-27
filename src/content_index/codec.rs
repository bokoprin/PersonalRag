//! Binary encoding/decoding, varint, delta-compressed posting list codec,
//! and sorted posting-list intersection primitives for `ContentIndex`.

use crate::hash::{FxBuildHasher, FxHashMap};
use std::io;

/// Fast two-pointer / galloping sorted `u32` slice intersection in-place.
#[inline]
pub(super) fn intersect_sorted_in_place(acc: &mut Vec<u32>, other: &[u32]) {
    let mut write = 0_usize;
    let mut i = 0_usize;
    let mut j = 0_usize;
    let a_len = acc.len();
    let b_len = other.len();
    if b_len > a_len.saturating_mul(8) {
        // Galloping / binary search when `other` is much larger than `acc`
        for read in 0..a_len {
            let target = acc[read];
            if j >= b_len {
                break;
            }
            match other[j..].binary_search(&target) {
                Ok(pos) => {
                    acc[write] = target;
                    write += 1;
                    j += pos + 1;
                }
                Err(pos) => {
                    j += pos;
                }
            }
        }
    } else {
        while i < a_len && j < b_len {
            let a = acc[i];
            let b = other[j];
            if a == b {
                acc[write] = a;
                write += 1;
                i += 1;
                j += 1;
            } else if a < b {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    acc.truncate(write);
}

pub(super) fn serialize_postings(map: &FxHashMap<u64, Vec<u32>>, out: &mut Vec<u8>) {
    let mut entries: Vec<(u64, &[u32])> = map.iter().map(|(&g, l)| (g, l.as_slice())).collect();
    entries.sort_unstable_by_key(|&(g, _)| g);
    let mut prev_gram = 0_u64;
    for (idx, (gram, list)) in entries.into_iter().enumerate() {
        let gdelta = if idx == 0 { gram } else { gram - prev_gram };
        prev_gram = gram;
        put_varint_u64(out, gdelta);
        put_varint_u64(out, list.len() as u64);
        let mut prev = 0_u32;
        for (i, &doc_id) in list.iter().enumerate() {
            let delta = if i == 0 { doc_id } else { doc_id - prev };
            prev = doc_id;
            put_varint_u64(out, u64::from(delta));
        }
    }
}

pub(super) fn deserialize_postings(
    bytes: &[u8],
    cur: &mut usize,
    count: usize,
    doc_count: usize,
) -> io::Result<FxHashMap<u64, Vec<u32>>> {
    let mut map = FxHashMap::with_capacity_and_hasher(count, FxBuildHasher::default());
    let mut prev_gram = 0_u64;
    for idx in 0..count {
        let gdelta = read_varint_u64(bytes, cur)?;
        let gram = if idx == 0 {
            gdelta
        } else {
            prev_gram
                .checked_add(gdelta)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "gram delta overflow"))?
        };
        prev_gram = gram;
        let len = read_varint_u64(bytes, cur)? as usize;
        if len > doc_count || len > bytes.len() - *cur {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid posting list length",
            ));
        }
        let mut list = Vec::with_capacity(len);
        let mut prev = 0_u32;
        for i in 0..len {
            let delta = u32::try_from(read_varint_u64(bytes, cur)?).map_err(io::Error::other)?;
            let val = prev
                .checked_add(delta)
                .filter(|val| (*val as usize) < doc_count && (i == 0 || delta != 0))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid posting document id")
                })?;
            prev = val;
            list.push(val);
        }
        map.insert(gram, list);
    }
    Ok(map)
}

#[inline]
pub(super) fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
pub(super) fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
pub(super) fn put_varint_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub(super) fn read_u32(bytes: &[u8], cur: &mut usize) -> io::Result<u32> {
    if *cur + 4 > bytes.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof u32"));
    }
    let v = u32::from_le_bytes(bytes[*cur..*cur + 4].try_into().unwrap());
    *cur += 4;
    Ok(v)
}
#[inline]
pub(super) fn read_u64(bytes: &[u8], cur: &mut usize) -> io::Result<u64> {
    if *cur + 8 > bytes.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof u64"));
    }
    let v = u64::from_le_bytes(bytes[*cur..*cur + 8].try_into().unwrap());
    *cur += 8;
    Ok(v)
}
#[inline]
pub(super) fn read_varint_u64(bytes: &[u8], cur: &mut usize) -> io::Result<u64> {
    let mut out = 0_u64;
    let mut shift = 0_u32;
    loop {
        if *cur >= bytes.len() || shift >= 64 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof varint"));
        }
        let b = bytes[*cur];
        *cur += 1;
        if shift == 63 && b > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint overflow",
            ));
        }
        out |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
}

#[inline]
pub(super) fn put_zigzag_i64(out: &mut Vec<u8>, v: i64) {
    let zz = ((v << 1) ^ (v >> 63)) as u64;
    put_varint_u64(out, zz);
}

#[inline]
pub(super) fn read_zigzag_i64(bytes: &[u8], cur: &mut usize) -> io::Result<i64> {
    let zz = read_varint_u64(bytes, cur)?;
    Ok(((zz >> 1) as i64) ^ -((zz & 1) as i64))
}

#[inline]
pub(super) fn put_varint_u128(out: &mut Vec<u8>, mut v: u128) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub(super) fn read_varint_u128(bytes: &[u8], cur: &mut usize) -> io::Result<u128> {
    let mut out = 0_u128;
    let mut shift = 0_u32;
    loop {
        if *cur >= bytes.len() || shift >= 128 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof varint128",
            ));
        }
        // (overflow guard for shift == 126 is in the loop body below)
        let b = bytes[*cur];
        *cur += 1;
        if shift == 126 && b > 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint128 overflow",
            ));
        }
        out |= u128::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_u128_roundtrip_and_overflow() {
        let mut out = Vec::new();
        put_varint_u128(&mut out, u128::MAX);
        let mut cur = 0_usize;
        assert_eq!(read_varint_u128(&out, &mut cur).unwrap(), u128::MAX);
        // shift == 126 with b > 3 overflows u128 and must be rejected.
        let bad = vec![0xff; 18];
        let mut cur = 0_usize;
        assert!(read_varint_u128(&bad, &mut cur).is_err());
    }
}
