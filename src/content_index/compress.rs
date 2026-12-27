//! Ultra-fast zero-dependency LZ4-style block compressor/decompressor.
//!
//! Designed for storing extracted UTF-8 document text compactly inside the
//! persistent content index while decompressing at multi-GB/s for exact
//! verification and preview generation.

use std::io;

const HASH_LOG: usize = 12;
const HASH_SIZE: usize = 1 << HASH_LOG;
const MIN_MATCH: usize = 4;
const MAX_DISTANCE: usize = 65_535;
const MFLIMIT: usize = 12;
const LAST_LITERALS: usize = 5;

#[inline]
fn hash4(v: u32) -> usize {
    ((v.wrapping_mul(2654435761_u32)) >> (32 - HASH_LOG)) as usize
}

#[inline]
fn read_u32_le(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]])
}

#[inline]
fn write_len(out: &mut Vec<u8>, mut len: usize) {
    while len >= 255 {
        out.push(255);
        len -= 255;
    }
    out.push(len as u8);
}

/// Compresses `src` into `out` (appending). Format is LZ4-block-compatible:
/// token byte `(lit_len_hi << 4) | match_len_lo`, optional extended lengths,
/// literal bytes, 2-byte little-endian offset, optional extended match length.
const SMALL_HASH_LOG: usize = 11;
const SMALL_HASH_SIZE: usize = 1 << SMALL_HASH_LOG;

#[inline]
fn hash4_small(v: u32) -> usize {
    ((v.wrapping_mul(2654435761_u32)) >> (32 - SMALL_HASH_LOG)) as usize
}

fn compress_into_small(src: &[u8], out: &mut Vec<u8>) {
    let mut table = [0_u16; SMALL_HASH_SIZE];
    let mut ip = 0_usize;
    let mut anchor = 0_usize;
    let limit = src.len() - MFLIMIT;
    let match_limit = src.len() - LAST_LITERALS;

    while ip < limit {
        let mut step = 1_usize;
        let mut search_match_nb = 1_usize << 6;
        let mut match_pos = 0_usize;
        let mut found = false;

        while ip < limit {
            let v = read_u32_le(src, ip);
            let h = hash4_small(v);
            let candidate = table[h] as usize;
            table[h] = ip as u16;

            if ip > candidate && read_u32_le(src, candidate) == v {
                match_pos = candidate;
                found = true;
                break;
            }
            ip += step;
            search_match_nb += 1;
            step = search_match_nb >> 6;
        }

        if !found {
            break;
        }

        while ip > anchor && match_pos > 0 && src[ip - 1] == src[match_pos - 1] {
            ip -= 1;
            match_pos -= 1;
        }

        let mut match_len = MIN_MATCH;
        while ip + match_len + 8 <= match_limit {
            let a = u64::from_ne_bytes(src[ip + match_len..ip + match_len + 8].try_into().unwrap());
            let b = u64::from_ne_bytes(
                src[match_pos + match_len..match_pos + match_len + 8]
                    .try_into()
                    .unwrap(),
            );
            let diff = a ^ b;
            if diff != 0 {
                #[cfg(target_endian = "little")]
                let common = (diff.trailing_zeros() / 8) as usize;
                #[cfg(target_endian = "big")]
                let common = (diff.leading_zeros() / 8) as usize;
                match_len += common;
                break;
            }
            match_len += 8;
        }
        while ip + match_len < match_limit && src[ip + match_len] == src[match_pos + match_len] {
            match_len += 1;
        }

        let lit_len = ip - anchor;
        let ml_code = match_len - MIN_MATCH;
        let token = ((lit_len.min(15) as u8) << 4) | (ml_code.min(15) as u8);
        out.push(token);
        if lit_len >= 15 {
            write_len(out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..ip]);
        let offset = (ip - match_pos) as u16;
        out.extend_from_slice(&offset.to_le_bytes());
        if ml_code >= 15 {
            write_len(out, ml_code - 15);
        }

        ip += match_len;
        anchor = ip;
        if ip < limit {
            let prev = ip.saturating_sub(2);
            table[hash4_small(read_u32_le(src, prev))] = prev as u16;
        }
    }

    if anchor < src.len() {
        emit_last_literals(&src[anchor..], out);
    }
}

pub fn compress_into(src: &[u8], out: &mut Vec<u8>) {
    if src.is_empty() {
        return;
    }
    if src.len() < MFLIMIT + 1 {
        emit_last_literals(src, out);
        return;
    }
    if src.len() <= u16::MAX as usize {
        compress_into_small(src, out);
        return;
    }

    let mut table = [0_u32; HASH_SIZE];
    let mut ip = 0_usize;
    let mut anchor = 0_usize;
    let limit = src.len() - MFLIMIT;
    let match_limit = src.len() - LAST_LITERALS;

    while ip < limit {
        let mut step = 1_usize;
        let mut search_match_nb = 1_usize << 6;
        let mut match_pos = 0_usize;
        let mut found = false;

        while ip < limit {
            let v = read_u32_le(src, ip);
            let h = hash4(v);
            let candidate = table[h] as usize;
            table[h] = ip as u32;

            if ip > candidate && ip - candidate <= MAX_DISTANCE && read_u32_le(src, candidate) == v
            {
                match_pos = candidate;
                found = true;
                break;
            }
            ip += step;
            search_match_nb += 1;
            step = search_match_nb >> 6;
        }

        if !found {
            break;
        }

        // Extend match backwards while possible
        while ip > anchor && match_pos > 0 && src[ip - 1] == src[match_pos - 1] {
            ip -= 1;
            match_pos -= 1;
        }

        // Extend match forwards using 8-byte word comparisons
        let mut match_len = MIN_MATCH;
        while ip + match_len + 8 <= match_limit {
            let a = u64::from_ne_bytes(src[ip + match_len..ip + match_len + 8].try_into().unwrap());
            let b = u64::from_ne_bytes(
                src[match_pos + match_len..match_pos + match_len + 8]
                    .try_into()
                    .unwrap(),
            );
            let diff = a ^ b;
            if diff != 0 {
                #[cfg(target_endian = "little")]
                let common = (diff.trailing_zeros() / 8) as usize;
                #[cfg(target_endian = "big")]
                let common = (diff.leading_zeros() / 8) as usize;
                match_len += common;
                break;
            }
            match_len += 8;
        }
        while ip + match_len < match_limit && src[ip + match_len] == src[match_pos + match_len] {
            match_len += 1;
        }

        let lit_len = ip - anchor;
        let ml_code = match_len - MIN_MATCH;
        let token = ((lit_len.min(15) as u8) << 4) | (ml_code.min(15) as u8);
        out.push(token);
        if lit_len >= 15 {
            write_len(out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..ip]);
        let offset = (ip - match_pos) as u16;
        out.extend_from_slice(&offset.to_le_bytes());
        if ml_code >= 15 {
            write_len(out, ml_code - 15);
        }

        ip += match_len;
        anchor = ip;
        if ip < limit {
            let prev = ip.saturating_sub(2);
            table[hash4(read_u32_le(src, prev))] = prev as u32;
        }
    }

    emit_last_literals(&src[anchor..], out);
}

#[inline]
fn emit_last_literals(lits: &[u8], out: &mut Vec<u8>) {
    let lit_len = lits.len();
    let token = (lit_len.min(15) as u8) << 4;
    out.push(token);
    if lit_len >= 15 {
        write_len(out, lit_len - 15);
    }
    out.extend_from_slice(lits);
}

/// Decompresses an LZ4-style block into `out` (clears `out` first) up to `expected_len`.
/// Decodes at most `limit` output bytes (stopping after the segment that
/// crosses the limit). Returns the number of bytes produced. When `limit`
/// is `usize::MAX` this is a full decode and the length is verified.
pub fn decompress_into_limit(
    src: &[u8],
    expected_len: usize,
    out: &mut Vec<u8>,
    limit: usize,
) -> io::Result<usize> {
    out.clear();
    // Every extended match-length byte contributes at most 255 output bytes.
    if expected_len > src.len().saturating_mul(255) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid lz4 expansion",
        ));
    }
    out.try_reserve(expected_len).map_err(io::Error::other)?;
    let mut ip = 0_usize;
    let len = src.len();

    while ip < len {
        let token = src[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated lz4 literal length",
                    ));
                }
                let b = src[ip] as usize;
                ip += 1;
                lit_len += b;
                if b != 255 {
                    break;
                }
            }
        }
        if lit_len > len - ip || lit_len > expected_len - out.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated lz4 literals",
            ));
        }
        if lit_len > 0 {
            let old_len = out.len();
            // SAFETY: `out.try_reserve(expected_len)` succeeded and `old_len + lit_len <= expected_len <= out.capacity()`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.as_ptr().add(ip),
                    out.as_mut_ptr().add(old_len),
                    lit_len,
                );
                out.set_len(old_len + lit_len);
            }
        }
        ip += lit_len;

        if out.len() >= limit {
            return Ok(out.len());
        }
        if ip >= len {
            break;
        }
        if ip + 2 > len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated lz4 offset",
            ));
        }
        let offset = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid lz4 match offset",
            ));
        }

        let mut match_len = (token & 0x0f) as usize + MIN_MATCH;
        if (token & 0x0f) == 15 {
            loop {
                if ip >= len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated lz4 match length",
                    ));
                }
                let b = src[ip] as usize;
                ip += 1;
                match_len += b;
                if b != 255 {
                    break;
                }
            }
        }

        if match_len > expected_len - out.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "lz4 match exceeds output size",
            ));
        }
        let old_len = out.len();
        let start = old_len - offset;
        if offset >= match_len {
            // SAFETY: `out.try_reserve(expected_len)` succeeded and `old_len + match_len <= expected_len <= out.capacity()`,
            // and `start + match_len <= old_len` so source and destination do not overlap.
            unsafe {
                let ptr = out.as_mut_ptr();
                std::ptr::copy_nonoverlapping(ptr.add(start), ptr.add(old_len), match_len);
                out.set_len(old_len + match_len);
            }
        } else if offset == 1 {
            // Fast RLE memset for single-byte repetition
            let b = out[start];
            // SAFETY: capacity verified above.
            unsafe {
                let ptr = out.as_mut_ptr();
                std::ptr::write_bytes(ptr.add(old_len), b, match_len);
                out.set_len(old_len + match_len);
            }
        } else {
            // Doubling non-overlapping chunk copy for overlapping matches
            // SAFETY: capacity verified above; each iteration copies at most `copied` bytes from initialized region.
            unsafe {
                let ptr = out.as_mut_ptr();
                let mut written = 0_usize;
                let mut chunk = offset;
                while written < match_len {
                    let to_copy = chunk.min(match_len - written);
                    std::ptr::copy_nonoverlapping(
                        ptr.add(start),
                        ptr.add(old_len + written),
                        to_copy,
                    );
                    written += to_copy;
                    chunk <<= 1;
                }
                out.set_len(old_len + match_len);
            }
        }
        if out.len() >= limit {
            return Ok(out.len());
        }
    }

    if limit == usize::MAX && out.len() != expected_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lz4 decompressed length mismatch",
        ));
    }
    Ok(out.len())
}

pub fn decompress_into(src: &[u8], expected_len: usize, out: &mut Vec<u8>) -> io::Result<()> {
    decompress_into_limit(src, expected_len, out, usize::MAX).map(|_| ())
}
