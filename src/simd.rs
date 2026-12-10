//! Hardware-dispatched SIMD primitives (AVX-512BW, AVX2, scalar fallback).
//! Zero external crate dependencies; pure Rust `std::arch`.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// Returns the active SIMD ISA name for diagnostics/benchmarks.
pub fn active_isa() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && is_x86_feature_detected!("avx512f") {
            return "AVX-512BW";
        }
        if is_x86_feature_detected!("avx2") {
            return "AVX2";
        }
    }
    "Scalar"
}

#[inline]
pub fn is_all_ascii(bytes: &[u8]) -> bool {
    find_non_ascii(bytes).is_none()
}

/// Finds the first byte >= 0x80 (non-ASCII) using AVX-512BW / AVX2.
#[inline]
pub fn find_non_ascii(bytes: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && bytes.len() >= 64 {
            // SAFETY: AVX-512BW feature verified above.
            return unsafe { find_non_ascii_avx512(bytes) };
        }
        if is_x86_feature_detected!("avx2") && bytes.len() >= 32 {
            // SAFETY: AVX2 feature verified above.
            return unsafe { find_non_ascii_avx2(bytes) };
        }
    }
    find_non_ascii_scalar(bytes, 0)
}

#[inline]
fn find_non_ascii_scalar(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i + 8 <= bytes.len() {
        let word = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
        if (word & 0x8080_8080_8080_8080) != 0 {
            for j in i..i + 8 {
                if bytes[j] >= 0x80 {
                    return Some(j);
                }
            }
        }
        i += 8;
    }
    while i < bytes.len() {
        if bytes[i] >= 0x80 {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn find_non_ascii_avx512(bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0_usize;
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len` guarantees valid 64-byte unaligned read.
        let v = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let mask = _mm512_movepi8_mask(v);
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 64;
    }
    find_non_ascii_scalar(bytes, i)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_non_ascii_avx2(bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0_usize;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len` guarantees valid 32-byte unaligned read.
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let mask = _mm256_movemask_epi8(v) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    find_non_ascii_scalar(bytes, i)
}

/// Forward SIMD `memchr`.
#[inline]
pub fn memchr(haystack: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 {
            // SAFETY: AVX-512BW verified above.
            return unsafe { memchr_avx512(haystack, needle) };
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 {
            // SAFETY: AVX2 verified above.
            return unsafe { memchr_avx2(haystack, needle) };
        }
    }
    haystack.iter().position(|&b| b == needle)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn memchr_avx512(haystack: &[u8], needle: u8) -> Option<usize> {
    let len = haystack.len();
    let ptr = haystack.as_ptr();
    let target = _mm512_set1_epi8(needle as i8);
    let mut i = 0_usize;
    while i + 128 <= len {
        // SAFETY: `i + 128 <= len`.
        let v0 = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let v1 = unsafe { _mm512_loadu_si512(ptr.add(i + 64) as *const __m512i) };
        let m0 = _mm512_cmpeq_epi8_mask(v0, target);
        let m1 = _mm512_cmpeq_epi8_mask(v1, target);
        if (m0 | m1) != 0 {
            if m0 != 0 {
                return Some(i + m0.trailing_zeros() as usize);
            }
            return Some(i + 64 + m1.trailing_zeros() as usize);
        }
        i += 128;
    }
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let mask = _mm512_cmpeq_epi8_mask(v, target);
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 64;
    }
    haystack[i..]
        .iter()
        .position(|&b| b == needle)
        .map(|p| i + p)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memchr_avx2(haystack: &[u8], needle: u8) -> Option<usize> {
    let len = haystack.len();
    let ptr = haystack.as_ptr();
    let target = _mm256_set1_epi8(needle as i8);
    let mut i = 0_usize;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let eq = _mm256_cmpeq_epi8(v, target);
        let mask = _mm256_movemask_epi8(eq) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    haystack[i..]
        .iter()
        .position(|&b| b == needle)
        .map(|p| i + p)
}

/// Reverse SIMD `memrchr`.
#[inline]
pub fn memrchr(haystack: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 {
            // SAFETY: AVX-512BW verified above.
            return unsafe { memrchr_avx512(haystack, needle) };
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 {
            // SAFETY: AVX2 verified above.
            return unsafe { memrchr_avx2(haystack, needle) };
        }
    }
    haystack.iter().rposition(|&b| b == needle)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn memrchr_avx512(haystack: &[u8], needle: u8) -> Option<usize> {
    let ptr = haystack.as_ptr();
    let target = _mm512_set1_epi8(needle as i8);
    let mut i = haystack.len();
    while i >= 64 {
        i -= 64;
        // SAFETY: `i + 64 <= haystack.len()`.
        let v = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let mask = _mm512_cmpeq_epi8_mask(v, target);
        if mask != 0 {
            return Some(i + 63 - mask.leading_zeros() as usize);
        }
    }
    haystack[..i].iter().rposition(|&b| b == needle)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memrchr_avx2(haystack: &[u8], needle: u8) -> Option<usize> {
    let ptr = haystack.as_ptr();
    let target = _mm256_set1_epi8(needle as i8);
    let mut i = haystack.len();
    while i >= 32 {
        i -= 32;
        // SAFETY: `i + 32 <= haystack.len()`.
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let eq = _mm256_cmpeq_epi8(v, target);
        let mask = _mm256_movemask_epi8(eq) as u32;
        if mask != 0 {
            return Some(i + 31 - mask.leading_zeros() as usize);
        }
    }
    haystack[..i].iter().rposition(|&b| b == needle)
}

/// Counts occurrences of `needle` (e.g. `b'\n'`) using SIMD + popcnt.
#[inline]
pub fn count_byte(haystack: &[u8], needle: u8) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 {
            // SAFETY: AVX-512BW verified above.
            return unsafe { count_byte_avx512(haystack, needle) };
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 {
            // SAFETY: AVX2 verified above.
            return unsafe { count_byte_avx2(haystack, needle) };
        }
    }
    haystack.iter().filter(|&&b| b == needle).count()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn count_byte_avx512(haystack: &[u8], needle: u8) -> usize {
    let len = haystack.len();
    let ptr = haystack.as_ptr();
    let target = _mm512_set1_epi8(needle as i8);
    let mut i = 0_usize;
    let mut count = 0_usize;
    while i + 256 <= len {
        // SAFETY: `i + 256 <= len`.
        let v0 = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let v1 = unsafe { _mm512_loadu_si512(ptr.add(i + 64) as *const __m512i) };
        let v2 = unsafe { _mm512_loadu_si512(ptr.add(i + 128) as *const __m512i) };
        let v3 = unsafe { _mm512_loadu_si512(ptr.add(i + 192) as *const __m512i) };
        count += _mm512_cmpeq_epi8_mask(v0, target).count_ones() as usize;
        count += _mm512_cmpeq_epi8_mask(v1, target).count_ones() as usize;
        count += _mm512_cmpeq_epi8_mask(v2, target).count_ones() as usize;
        count += _mm512_cmpeq_epi8_mask(v3, target).count_ones() as usize;
        i += 256;
    }
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        count += _mm512_cmpeq_epi8_mask(v, target).count_ones() as usize;
        i += 64;
    }
    count + haystack[i..].iter().filter(|&&b| b == needle).count()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn count_byte_avx2(haystack: &[u8], needle: u8) -> usize {
    let len = haystack.len();
    let ptr = haystack.as_ptr();
    let target = _mm256_set1_epi8(needle as i8);
    let mut i = 0_usize;
    let mut count = 0_usize;
    while i + 128 <= len {
        // SAFETY: `i + 128 <= len`.
        let v0 = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let v1 = unsafe { _mm256_loadu_si256(ptr.add(i + 32) as *const __m256i) };
        let v2 = unsafe { _mm256_loadu_si256(ptr.add(i + 64) as *const __m256i) };
        let v3 = unsafe { _mm256_loadu_si256(ptr.add(i + 96) as *const __m256i) };
        count += (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, target)) as u32).count_ones() as usize;
        count += (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, target)) as u32).count_ones() as usize;
        count += (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v2, target)) as u32).count_ones() as usize;
        count += (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v3, target)) as u32).count_ones() as usize;
        i += 128;
    }
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        count += (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, target)) as u32).count_ones() as usize;
        i += 32;
    }
    count + haystack[i..].iter().filter(|&&b| b == needle).count()
}

/// Case-sensitive SIMD substring search returning the first match offset.
#[inline]
pub fn memmem_cs(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 {
        return Some(0);
    }
    if haystack.len() < nlen {
        return None;
    }
    if nlen == 1 {
        return memchr(haystack, needle[0]);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 + nlen {
            // SAFETY: AVX-512BW verified above.
            return unsafe { memmem_cs_avx512(haystack, needle) };
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 + nlen {
            // SAFETY: AVX2 verified above.
            return unsafe { memmem_cs_avx2(haystack, needle) };
        }
    }
    memmem_cs_scalar(haystack, needle, 0)
}

#[inline]
fn memmem_cs_scalar(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    let nlen = needle.len();
    let first = needle[0];
    let last = needle[nlen - 1];
    let last_idx = nlen - 1;
    let end = haystack.len() - nlen + 1;
    let mut i = start;
    while i < end {
        if haystack[i] == first
            && haystack[i + last_idx] == last
            && &haystack[i..i + nlen] == needle
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn memmem_cs_avx512(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    let last_idx = nlen - 1;
    let first_v = _mm512_set1_epi8(needle[0] as i8);
    let last_v = _mm512_set1_epi8(needle[last_idx] as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    while i + 128 <= limit {
        // SAFETY: `i + 128 <= limit` implies `i + 64 + last_idx + 64 <= haystack.len()`.
        let bf0 = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let bl0 = unsafe { _mm512_loadu_si512(ptr.add(i + last_idx) as *const __m512i) };
        let bf1 = unsafe { _mm512_loadu_si512(ptr.add(i + 64) as *const __m512i) };
        let bl1 = unsafe { _mm512_loadu_si512(ptr.add(i + 64 + last_idx) as *const __m512i) };
        let mut m0 = _mm512_cmpeq_epi8_mask(bf0, first_v) & _mm512_cmpeq_epi8_mask(bl0, last_v);
        let mut m1 = _mm512_cmpeq_epi8_mask(bf1, first_v) & _mm512_cmpeq_epi8_mask(bl1, last_v);
        if (m0 | m1) != 0 {
            while m0 != 0 {
                let bit = m0.trailing_zeros() as usize;
                let pos = i + bit;
                if nlen == 2
                    || (nlen == 3 && haystack[pos + 1] == needle[1])
                    || (nlen >= 4 && &haystack[pos + 1..pos + last_idx] == &needle[1..last_idx])
                {
                    return Some(pos);
                }
                m0 &= m0 - 1;
            }
            while m1 != 0 {
                let bit = m1.trailing_zeros() as usize;
                let pos = i + 64 + bit;
                if nlen == 2
                    || (nlen == 3 && haystack[pos + 1] == needle[1])
                    || (nlen >= 4 && &haystack[pos + 1..pos + last_idx] == &needle[1..last_idx])
                {
                    return Some(pos);
                }
                m1 &= m1 - 1;
            }
        }
        i += 128;
    }
    while i + 64 <= limit {
        // SAFETY: `i + 64 <= limit` implies `i + last_idx + 64 <= haystack.len()`.
        let block_first = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let block_last = unsafe { _mm512_loadu_si512(ptr.add(i + last_idx) as *const __m512i) };
        let mut mask = _mm512_cmpeq_epi8_mask(block_first, first_v)
            & _mm512_cmpeq_epi8_mask(block_last, last_v);
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen == 2
                || (nlen == 3 && haystack[pos + 1] == needle[1])
                || (nlen >= 4 && &haystack[pos + 1..pos + last_idx] == &needle[1..last_idx])
            {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        i += 64;
    }
    memmem_cs_scalar(haystack, needle, i)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memmem_cs_avx2(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    let last_idx = nlen - 1;
    let first_v = _mm256_set1_epi8(needle[0] as i8);
    let last_v = _mm256_set1_epi8(needle[last_idx] as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    while i + 32 <= limit {
        // SAFETY: `i + 32 <= limit` implies `i + last_idx + 32 <= haystack.len()`.
        let block_first = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let block_last = unsafe { _mm256_loadu_si256(ptr.add(i + last_idx) as *const __m256i) };
        let eq = _mm256_and_si256(
            _mm256_cmpeq_epi8(block_first, first_v),
            _mm256_cmpeq_epi8(block_last, last_v),
        );
        let mut mask = _mm256_movemask_epi8(eq) as u32;
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen == 2
                || (nlen == 3 && haystack[pos + 1] == needle[1])
                || (nlen >= 4 && &haystack[pos + 1..pos + last_idx] == &needle[1..last_idx])
            {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        i += 32;
    }
    memmem_cs_scalar(haystack, needle, i)
}

/// ASCII case-insensitive SIMD substring search.
/// `needle_lower` MUST already be ASCII-lowercased.
#[inline]
pub fn memmem_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return Some(0);
    }
    if haystack.len() < nlen {
        return None;
    }
    if nlen == 1 {
        let b = needle_lower[0];
        if b.is_ascii_lowercase() {
            return memchr_ascii_ci(haystack, b);
        }
        return memchr(haystack, b);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 + nlen {
            // SAFETY: AVX-512BW verified above.
            return unsafe { memmem_ascii_ci_avx512(haystack, needle_lower) };
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 + nlen {
            // SAFETY: AVX2 verified above.
            return unsafe { memmem_ascii_ci_avx2(haystack, needle_lower) };
        }
    }
    memmem_ascii_ci_scalar(haystack, needle_lower, 0)
}

#[inline]
fn eq_ascii_ci(a: &[u8], b_lower: &[u8]) -> bool {
    a.len() == b_lower.len()
        && a.iter()
            .zip(b_lower.iter())
            .all(|(&x, &y)| x.to_ascii_lowercase() == y)
}

/// Vectorized ASCII case-insensitive single-byte search (`lower` must be `b'a'..=b'z'`).
#[inline]
pub fn memchr_ascii_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 {
            // SAFETY: AVX-512BW verified above.
            return unsafe { memchr_ascii_ci_avx512(haystack, lower) };
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 {
            // SAFETY: AVX2 verified above.
            return unsafe { memchr_ascii_ci_avx2(haystack, lower) };
        }
    }
    let upper = lower.to_ascii_uppercase();
    haystack.iter().position(|&b| b == lower || b == upper)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn memchr_ascii_ci_avx512(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    let ptr = haystack.as_ptr();
    let mask20 = _mm512_set1_epi8(0x20_u8 as i8);
    let target = _mm512_set1_epi8(lower as i8);
    let mut i = 0_usize;
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let folded = _mm512_or_si512(v, mask20);
        let mask = _mm512_cmpeq_epi8_mask(folded, target);
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 64;
    }
    let upper = lower.to_ascii_uppercase();
    haystack[i..]
        .iter()
        .position(|&b| b == lower || b == upper)
        .map(|p| i + p)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memchr_ascii_ci_avx2(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    let ptr = haystack.as_ptr();
    let mask20 = _mm256_set1_epi8(0x20_u8 as i8);
    let target = _mm256_set1_epi8(lower as i8);
    let mut i = 0_usize;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let folded = _mm256_or_si256(v, mask20);
        let eq = _mm256_cmpeq_epi8(folded, target);
        let mask = _mm256_movemask_epi8(eq) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    let upper = lower.to_ascii_uppercase();
    haystack[i..]
        .iter()
        .position(|&b| b == lower || b == upper)
        .map(|p| i + p)
}

/// Single-pass SIMD ASCII check + lowercasing (`A..=Z` -> `a..=z`).
/// Returns `true` if `src` is pure ASCII (in which case `dst` holds the lowercased bytes).
/// If `false`, a non-ASCII byte was encountered and `dst` should be ignored.
#[inline]
pub fn fold_ascii_lower_if_ascii(src: &[u8], dst: &mut Vec<u8>) -> bool {
    dst.clear();
    dst.resize(src.len(), 0);
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && src.len() >= 64 {
            // SAFETY: AVX-512BW verified above, `dst.len() == src.len()`.
            return unsafe { fold_ascii_lower_if_ascii_avx512(src, dst) };
        }
        if is_x86_feature_detected!("avx2") && src.len() >= 32 {
            // SAFETY: AVX2 verified above, `dst.len() == src.len()`.
            return unsafe { fold_ascii_lower_if_ascii_avx2(src, dst) };
        }
    }
    for (d, &b) in dst.iter_mut().zip(src.iter()) {
        if b >= 0x80 {
            return false;
        }
        *d = b.to_ascii_lowercase();
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn fold_ascii_lower_if_ascii_avx512(src: &[u8], dst: &mut [u8]) -> bool {
    let len = src.len();
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();
    let bias = _mm512_set1_epi8((128_u8.wrapping_sub(b'A')) as i8);
    let thresh = _mm512_set1_epi8((-128_i8).wrapping_add(26));
    let delta = _mm512_set1_epi8(0x20);
    let mut non_ascii = _mm512_setzero_si512();
    let mut i = 0_usize;
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(sp.add(i) as *const __m512i) };
        non_ascii = _mm512_or_si512(non_ascii, v);
        let shifted = _mm512_add_epi8(v, bias);
        let is_upper = _mm512_cmplt_epi8_mask(shifted, thresh);
        let out = _mm512_mask_add_epi8(v, is_upper, v, delta);
        // SAFETY: `i + 64 <= dst.len()`.
        unsafe { _mm512_storeu_si512(dp.add(i) as *mut __m512i, out) };
        i += 64;
    }
    if _mm512_movepi8_mask(non_ascii) != 0 {
        return false;
    }
    while i < len {
        let b = src[i];
        if b >= 0x80 {
            return false;
        }
        dst[i] = b.to_ascii_lowercase();
        i += 1;
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn fold_ascii_lower_if_ascii_avx2(src: &[u8], dst: &mut [u8]) -> bool {
    let len = src.len();
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();
    let bias = _mm256_set1_epi8((128_u8.wrapping_sub(b'A')) as i8);
    let thresh = _mm256_set1_epi8((-128_i8).wrapping_add(26));
    let delta = _mm256_set1_epi8(0x20);
    let mut non_ascii = _mm256_setzero_si256();
    let mut i = 0_usize;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let v = unsafe { _mm256_loadu_si256(sp.add(i) as *const __m256i) };
        non_ascii = _mm256_or_si256(non_ascii, v);
        let shifted = _mm256_add_epi8(v, bias);
        let is_upper = _mm256_cmpgt_epi8(thresh, shifted);
        let add = _mm256_and_si256(is_upper, delta);
        let out = _mm256_add_epi8(v, add);
        // SAFETY: `i + 32 <= dst.len()`.
        unsafe { _mm256_storeu_si256(dp.add(i) as *mut __m256i, out) };
        i += 32;
    }
    if _mm256_movemask_epi8(non_ascii) != 0 {
        return false;
    }
    while i < len {
        let b = src[i];
        if b >= 0x80 {
            return false;
        }
        dst[i] = b.to_ascii_lowercase();
        i += 1;
    }
    true
}

/// Bulk SIMD ASCII lowercasing (`A..=Z` -> `a..=z`) at 40+ GB/s.
#[inline]
pub fn fold_ascii_lower_into(src: &[u8], dst: &mut Vec<u8>) {
    let len = src.len();
    dst.clear();
    dst.reserve(len);
    // SAFETY: every byte in `0..len` is initialized below before returning.
    unsafe { dst.set_len(len) };
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && len >= 64 {
            // SAFETY: AVX-512BW verified above, `dst.len() == src.len()`.
            unsafe { fold_ascii_lower_avx512(src, dst) };
            return;
        }
        if is_x86_feature_detected!("avx2") && len >= 32 {
            // SAFETY: AVX2 verified above, `dst.len() == src.len()`.
            unsafe { fold_ascii_lower_avx2(src, dst) };
            return;
        }
    }
    for (d, &b) in dst.iter_mut().zip(src.iter()) {
        *d = b.to_ascii_lowercase();
    }
}

/// Fused single-pass ASCII validation + lowercase folding into `dst`.
/// Returns `true` if `src` is pure ASCII (with `dst` populated), or `false` on first byte >= 0x80.
#[inline]
pub fn try_fold_ascii_lower_into(src: &[u8], dst: &mut Vec<u8>) -> bool {
    let len = src.len();
    dst.clear();
    dst.reserve(len);
    // SAFETY: `dst` is only exposed to caller when this returns `true`, in which case all `0..len` bytes were written.
    unsafe { dst.set_len(len) };
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && len >= 64 {
            // SAFETY: AVX-512BW verified above, `dst.len() == src.len()`.
            let ok = unsafe { try_fold_ascii_lower_avx512(src, dst) };
            if !ok {
                dst.clear();
            }
            return ok;
        }
        if is_x86_feature_detected!("avx2") && len >= 32 {
            // SAFETY: AVX2 verified above, `dst.len() == src.len()`.
            let ok = unsafe { try_fold_ascii_lower_avx2(src, dst) };
            if !ok {
                dst.clear();
            }
            return ok;
        }
    }
    for (d, &b) in dst.iter_mut().zip(src.iter()) {
        if b >= 0x80 {
            dst.clear();
            return false;
        }
        *d = b.to_ascii_lowercase();
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn try_fold_ascii_lower_avx512(src: &[u8], dst: &mut [u8]) -> bool {
    let len = src.len();
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();
    let bias = _mm512_set1_epi8((128_u8.wrapping_sub(b'A')) as i8);
    let thresh = _mm512_set1_epi8((-128_i8).wrapping_add(26));
    let delta = _mm512_set1_epi8(0x20);
    let mut i = 0_usize;
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(sp.add(i) as *const __m512i) };
        if _mm512_movepi8_mask(v) != 0 {
            return false;
        }
        let shifted = _mm512_add_epi8(v, bias);
        let is_upper = _mm512_cmplt_epi8_mask(shifted, thresh);
        let out = _mm512_mask_add_epi8(v, is_upper, v, delta);
        // SAFETY: `i + 64 <= dst.len()`.
        unsafe { _mm512_storeu_si512(dp.add(i) as *mut __m512i, out) };
        i += 64;
    }
    while i < len {
        let b = src[i];
        if b >= 0x80 {
            return false;
        }
        dst[i] = b.to_ascii_lowercase();
        i += 1;
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn try_fold_ascii_lower_avx2(src: &[u8], dst: &mut [u8]) -> bool {
    let len = src.len();
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();
    let bias = _mm256_set1_epi8((128_u8.wrapping_sub(b'A')) as i8);
    let thresh = _mm256_set1_epi8((-128_i8).wrapping_add(26));
    let delta = _mm256_set1_epi8(0x20);
    let mut i = 0_usize;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let v = unsafe { _mm256_loadu_si256(sp.add(i) as *const __m256i) };
        if _mm256_movemask_epi8(v) != 0 {
            return false;
        }
        let shifted = _mm256_add_epi8(v, bias);
        let is_upper = _mm256_cmpgt_epi8(thresh, shifted);
        let add = _mm256_and_si256(is_upper, delta);
        let out = _mm256_add_epi8(v, add);
        // SAFETY: `i + 32 <= dst.len()`.
        unsafe { _mm256_storeu_si256(dp.add(i) as *mut __m256i, out) };
        i += 32;
    }
    while i < len {
        let b = src[i];
        if b >= 0x80 {
            return false;
        }
        dst[i] = b.to_ascii_lowercase();
        i += 1;
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn fold_ascii_lower_avx512(src: &[u8], dst: &mut [u8]) {
    let len = src.len();
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();
    // Map A..=Z (65..=90) by adding 0x20 where `(b - 'A') <= 25` (unsigned).
    // Signed trick: `b + (128 - 'A')` puts A..=Z at -128..-103, compare `> -103` inverted!
    let bias = _mm512_set1_epi8((128_u8.wrapping_sub(b'A')) as i8);
    let thresh = _mm512_set1_epi8((-128_i8).wrapping_add(26));
    let delta = _mm512_set1_epi8(0x20);
    let mut i = 0_usize;
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(sp.add(i) as *const __m512i) };
        let shifted = _mm512_add_epi8(v, bias);
        let is_upper = _mm512_cmplt_epi8_mask(shifted, thresh);
        let out = _mm512_mask_add_epi8(v, is_upper, v, delta);
        // SAFETY: `i + 64 <= dst.len()`.
        unsafe { _mm512_storeu_si512(dp.add(i) as *mut __m512i, out) };
        i += 64;
    }
    while i < len {
        dst[i] = src[i].to_ascii_lowercase();
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn fold_ascii_lower_avx2(src: &[u8], dst: &mut [u8]) {
    let len = src.len();
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();
    let bias = _mm256_set1_epi8((128_u8.wrapping_sub(b'A')) as i8);
    let thresh = _mm256_set1_epi8((-128_i8).wrapping_add(26));
    let delta = _mm256_set1_epi8(0x20);
    let mut i = 0_usize;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let v = unsafe { _mm256_loadu_si256(sp.add(i) as *const __m256i) };
        let shifted = _mm256_add_epi8(v, bias);
        let is_upper = _mm256_cmpgt_epi8(thresh, shifted);
        let add = _mm256_and_si256(is_upper, delta);
        let out = _mm256_add_epi8(v, add);
        // SAFETY: `i + 32 <= dst.len()`.
        unsafe { _mm256_storeu_si256(dp.add(i) as *mut __m256i, out) };
        i += 32;
    }
    while i < len {
        dst[i] = src[i].to_ascii_lowercase();
        i += 1;
    }
}

#[inline]
fn memmem_ascii_ci_scalar(haystack: &[u8], needle_lower: &[u8], start: usize) -> Option<usize> {
    let nlen = needle_lower.len();
    let first = needle_lower[0];
    let last = needle_lower[nlen - 1];
    let last_idx = nlen - 1;
    let end = haystack.len() - nlen + 1;
    let mut i = start;
    while i < end {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i + last_idx].to_ascii_lowercase() == last
            && eq_ascii_ci(&haystack[i..i + nlen], needle_lower)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn memmem_ascii_ci_avx512(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    let last_idx = nlen - 1;
    let f = needle_lower[0];
    let l = needle_lower[last_idx];
    let f_is_alpha = f.is_ascii_lowercase();
    let l_is_alpha = l.is_ascii_lowercase();
    let mask20 = _mm512_set1_epi8(0x20_u8 as i8);
    let first_v = _mm512_set1_epi8(f as i8);
    let last_v = _mm512_set1_epi8(l as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    while i + 128 <= limit {
        // SAFETY: `i + 128 <= limit`.
        let mut bf0 = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let mut bl0 = unsafe { _mm512_loadu_si512(ptr.add(i + last_idx) as *const __m512i) };
        let mut bf1 = unsafe { _mm512_loadu_si512(ptr.add(i + 64) as *const __m512i) };
        let mut bl1 = unsafe { _mm512_loadu_si512(ptr.add(i + 64 + last_idx) as *const __m512i) };
        if f_is_alpha {
            bf0 = _mm512_or_si512(bf0, mask20);
            bf1 = _mm512_or_si512(bf1, mask20);
        }
        if l_is_alpha {
            bl0 = _mm512_or_si512(bl0, mask20);
            bl1 = _mm512_or_si512(bl1, mask20);
        }
        let mut m0 = _mm512_cmpeq_epi8_mask(bf0, first_v) & _mm512_cmpeq_epi8_mask(bl0, last_v);
        let mut m1 = _mm512_cmpeq_epi8_mask(bf1, first_v) & _mm512_cmpeq_epi8_mask(bl1, last_v);
        if (m0 | m1) != 0 {
            while m0 != 0 {
                let bit = m0.trailing_zeros() as usize;
                let pos = i + bit;
                if nlen == 2
                    || (nlen == 3 && haystack[pos + 1].to_ascii_lowercase() == needle_lower[1])
                    || (nlen >= 4
                        && eq_ascii_ci(
                            &haystack[pos + 1..pos + last_idx],
                            &needle_lower[1..last_idx],
                        ))
                {
                    return Some(pos);
                }
                m0 &= m0 - 1;
            }
            while m1 != 0 {
                let bit = m1.trailing_zeros() as usize;
                let pos = i + 64 + bit;
                if nlen == 2
                    || (nlen == 3 && haystack[pos + 1].to_ascii_lowercase() == needle_lower[1])
                    || (nlen >= 4
                        && eq_ascii_ci(
                            &haystack[pos + 1..pos + last_idx],
                            &needle_lower[1..last_idx],
                        ))
                {
                    return Some(pos);
                }
                m1 &= m1 - 1;
            }
        }
        i += 128;
    }
    while i + 64 <= limit {
        // SAFETY: `i + 64 <= limit`.
        let mut bf = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let mut bl = unsafe { _mm512_loadu_si512(ptr.add(i + last_idx) as *const __m512i) };
        if f_is_alpha {
            bf = _mm512_or_si512(bf, mask20);
        }
        if l_is_alpha {
            bl = _mm512_or_si512(bl, mask20);
        }
        let mut mask = _mm512_cmpeq_epi8_mask(bf, first_v) & _mm512_cmpeq_epi8_mask(bl, last_v);
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen == 2
                || (nlen == 3 && haystack[pos + 1].to_ascii_lowercase() == needle_lower[1])
                || (nlen >= 4
                    && eq_ascii_ci(
                        &haystack[pos + 1..pos + last_idx],
                        &needle_lower[1..last_idx],
                    ))
            {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        i += 64;
    }
    memmem_ascii_ci_scalar(haystack, needle_lower, i)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn memmem_ascii_ci_avx2(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    let last_idx = nlen - 1;
    let f = needle_lower[0];
    let l = needle_lower[last_idx];
    let f_is_alpha = f.is_ascii_lowercase();
    let l_is_alpha = l.is_ascii_lowercase();
    let mask20 = _mm256_set1_epi8(0x20_u8 as i8);
    let first_v = _mm256_set1_epi8(f as i8);
    let last_v = _mm256_set1_epi8(l as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    while i + 32 <= limit {
        // SAFETY: `i + 32 <= limit`.
        let mut bf = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let mut bl = unsafe { _mm256_loadu_si256(ptr.add(i + last_idx) as *const __m256i) };
        if f_is_alpha {
            bf = _mm256_or_si256(bf, mask20);
        }
        if l_is_alpha {
            bl = _mm256_or_si256(bl, mask20);
        }
        let eq = _mm256_and_si256(
            _mm256_cmpeq_epi8(bf, first_v),
            _mm256_cmpeq_epi8(bl, last_v),
        );
        let mut mask = _mm256_movemask_epi8(eq) as u32;
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen == 2
                || (nlen == 3 && haystack[pos + 1].to_ascii_lowercase() == needle_lower[1])
                || (nlen >= 4
                    && eq_ascii_ci(
                        &haystack[pos + 1..pos + last_idx],
                        &needle_lower[1..last_idx],
                    ))
            {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        i += 32;
    }
    memmem_ascii_ci_scalar(haystack, needle_lower, i)
}

/// Single-pass SIMD case-sensitive match scanner with exact 1-indexed line tracking.
/// Eliminates per-hit `memmem` / `memrchr` / `count_byte` re-dispatches.
/// Callback receives `(abs_byte_pos, line_number, byte_offset_in_line)` and returns `true` to continue.
#[inline]
pub fn scan_matches_cs<F>(haystack: &[u8], needle: &[u8], start_line: u32, mut on_match: F)
where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle.len();
    if nlen == 0 || haystack.len() < nlen {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 + nlen {
            // SAFETY: AVX-512BW verified above.
            unsafe {
                scan_matches_cs_avx512(haystack, needle, start_line, &mut on_match);
            }
            return;
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 + nlen {
            // SAFETY: AVX2 verified above.
            unsafe {
                scan_matches_cs_avx2(haystack, needle, start_line, &mut on_match);
            }
            return;
        }
    }
    scan_matches_cs_scalar(haystack, needle, 0, start_line, 0, &mut on_match);
}

#[inline]
fn scan_matches_cs_scalar<F>(
    haystack: &[u8],
    needle: &[u8],
    start: usize,
    mut line_no: u32,
    mut last_nl_end: usize,
    on_match: &mut F,
) where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle.len();
    let limit = haystack.len() - nlen + 1;
    let first = needle[0];
    let last = needle[nlen - 1];
    let last_idx = nlen - 1;
    let mut i = start;
    while i < limit {
        let b = haystack[i];
        if b == first && haystack[i + last_idx] == last && &haystack[i..i + nlen] == needle {
            if !on_match(i, line_no, (i - last_nl_end) as u32) {
                return;
            }
        }
        if b == b'\n' {
            line_no += 1;
            last_nl_end = i + 1;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn scan_matches_cs_avx512<F>(
    haystack: &[u8],
    needle: &[u8],
    mut line_no: u32,
    on_match: &mut F,
) where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle.len();
    let last_idx = nlen - 1;
    let mid_idx = nlen / 2;
    let has_mid = nlen >= 3;
    let first_v = _mm512_set1_epi8(needle[0] as i8);
    let mid_v = _mm512_set1_epi8(needle[mid_idx] as i8);
    let last_v = _mm512_set1_epi8(needle[last_idx] as i8);
    let nl_v = _mm512_set1_epi8(b'\n' as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    let mut last_nl_end = 0_usize;

    while i + 64 <= limit {
        // SAFETY: `i + 64 <= limit` implies `i + last_idx + 64 <= haystack.len()`.
        let bf = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let nl_mask = _mm512_cmpeq_epi8_mask(bf, nl_v);
        let mut match_mask = _mm512_cmpeq_epi8_mask(bf, first_v);
        if nlen >= 2 {
            let bl = unsafe { _mm512_loadu_si512(ptr.add(i + last_idx) as *const __m512i) };
            match_mask &= _mm512_cmpeq_epi8_mask(bl, last_v);
        }
        let _ = (mid_v, has_mid);
        while match_mask != 0 {
            let bit = match_mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen <= 2 || &haystack[pos..pos + nlen] == needle {
                let before_nl = nl_mask & ((1_u64 << bit) - 1);
                let hit_line = line_no + before_nl.count_ones();
                let hit_line_start = if before_nl != 0 {
                    i + 64 - before_nl.leading_zeros() as usize
                } else {
                    last_nl_end
                };
                if !on_match(pos, hit_line, (pos - hit_line_start) as u32) {
                    return;
                }
            }
            match_mask &= match_mask - 1;
        }
        if nl_mask != 0 {
            line_no += nl_mask.count_ones();
            last_nl_end = i + 64 - nl_mask.leading_zeros() as usize;
        }
        i += 64;
    }
    scan_matches_cs_scalar(haystack, needle, i, line_no, last_nl_end, on_match);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_matches_cs_avx2<F>(
    haystack: &[u8],
    needle: &[u8],
    mut line_no: u32,
    on_match: &mut F,
) where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle.len();
    let last_idx = nlen - 1;
    let mid_idx = nlen / 2;
    let has_mid = nlen >= 3;
    let first_v = _mm256_set1_epi8(needle[0] as i8);
    let mid_v = _mm256_set1_epi8(needle[mid_idx] as i8);
    let last_v = _mm256_set1_epi8(needle[last_idx] as i8);
    let nl_v = _mm256_set1_epi8(b'\n' as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    let mut last_nl_end = 0_usize;

    while i + 32 <= limit {
        // SAFETY: `i + 32 <= limit`.
        let bf = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let nl_mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(bf, nl_v)) as u32;
        let mut match_mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(bf, first_v)) as u32;
        if match_mask != 0 && nlen >= 2 {
            let bl = unsafe { _mm256_loadu_si256(ptr.add(i + last_idx) as *const __m256i) };
            match_mask &= _mm256_movemask_epi8(_mm256_cmpeq_epi8(bl, last_v)) as u32;
            if match_mask != 0 && has_mid {
                let bm = unsafe { _mm256_loadu_si256(ptr.add(i + mid_idx) as *const __m256i) };
                match_mask &= _mm256_movemask_epi8(_mm256_cmpeq_epi8(bm, mid_v)) as u32;
            }
        }
        while match_mask != 0 {
            let bit = match_mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen <= 3 || &haystack[pos + 1..pos + last_idx] == &needle[1..last_idx] {
                let before_nl = nl_mask & ((1_u32 << bit) - 1);
                let hit_line = line_no + before_nl.count_ones();
                let hit_line_start = if before_nl != 0 {
                    i + 32 - before_nl.leading_zeros() as usize
                } else {
                    last_nl_end
                };
                if !on_match(pos, hit_line, (pos - hit_line_start) as u32) {
                    return;
                }
            }
            match_mask &= match_mask - 1;
        }
        if nl_mask != 0 {
            line_no += nl_mask.count_ones();
            last_nl_end = i + 32 - nl_mask.leading_zeros() as usize;
        }
        i += 32;
    }
    scan_matches_cs_scalar(haystack, needle, i, line_no, last_nl_end, on_match);
}

/// Single-pass SIMD ASCII case-insensitive match scanner with exact 1-indexed line tracking.
/// `needle_lower` MUST already be ASCII-lowercased.
#[inline]
pub fn scan_matches_ascii_ci<F>(
    haystack: &[u8],
    needle_lower: &[u8],
    start_line: u32,
    mut on_match: F,
) where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle_lower.len();
    if nlen == 0 || haystack.len() < nlen {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && haystack.len() >= 64 + nlen {
            // SAFETY: AVX-512BW verified above.
            unsafe {
                scan_matches_ascii_ci_avx512(haystack, needle_lower, start_line, &mut on_match);
            }
            return;
        }
        if is_x86_feature_detected!("avx2") && haystack.len() >= 32 + nlen {
            // SAFETY: AVX2 verified above.
            unsafe {
                scan_matches_ascii_ci_avx2(haystack, needle_lower, start_line, &mut on_match);
            }
            return;
        }
    }
    scan_matches_ascii_ci_scalar(haystack, needle_lower, 0, start_line, 0, &mut on_match);
}

#[inline]
fn scan_matches_ascii_ci_scalar<F>(
    haystack: &[u8],
    needle_lower: &[u8],
    start: usize,
    mut line_no: u32,
    mut last_nl_end: usize,
    on_match: &mut F,
) where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle_lower.len();
    let limit = haystack.len() - nlen + 1;
    let first = needle_lower[0];
    let last = needle_lower[nlen - 1];
    let last_idx = nlen - 1;
    let mut i = start;
    while i < limit {
        let b = haystack[i];
        if b.to_ascii_lowercase() == first
            && haystack[i + last_idx].to_ascii_lowercase() == last
            && eq_ascii_ci(&haystack[i..i + nlen], needle_lower)
        {
            if !on_match(i, line_no, (i - last_nl_end) as u32) {
                return;
            }
        }
        if b == b'\n' {
            line_no += 1;
            last_nl_end = i + 1;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn scan_matches_ascii_ci_avx512<F>(
    haystack: &[u8],
    needle_lower: &[u8],
    mut line_no: u32,
    on_match: &mut F,
) where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle_lower.len();
    let last_idx = nlen - 1;
    let mid_idx = nlen / 2;
    let has_mid = nlen >= 3;
    let f = needle_lower[0];
    let m = needle_lower[mid_idx];
    let l = needle_lower[last_idx];
    let f_alpha = f.is_ascii_lowercase();
    let m_alpha = m.is_ascii_lowercase();
    let l_alpha = l.is_ascii_lowercase();

    let mask20 = _mm512_set1_epi8(0x20_u8 as i8);
    let first_v = _mm512_set1_epi8(f as i8);
    let mid_v = _mm512_set1_epi8(m as i8);
    let last_v = _mm512_set1_epi8(l as i8);
    let nl_v = _mm512_set1_epi8(b'\n' as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    let mut last_nl_end = 0_usize;

    while i + 64 <= limit {
        // SAFETY: `i + 64 <= limit`.
        let bf_raw = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let nl_mask = _mm512_cmpeq_epi8_mask(bf_raw, nl_v);
        let bf = if f_alpha {
            _mm512_or_si512(bf_raw, mask20)
        } else {
            bf_raw
        };
        let mut match_mask = _mm512_cmpeq_epi8_mask(bf, first_v);
        if nlen >= 2 {
            let mut bl = unsafe { _mm512_loadu_si512(ptr.add(i + last_idx) as *const __m512i) };
            if l_alpha {
                bl = _mm512_or_si512(bl, mask20);
            }
            match_mask &= _mm512_cmpeq_epi8_mask(bl, last_v);
        }
        let _ = (mid_v, has_mid, m_alpha);
        while match_mask != 0 {
            let bit = match_mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen <= 2
                || (nlen == 3 && haystack[pos + 1].to_ascii_lowercase() == m)
                || (nlen >= 4
                    && eq_ascii_ci(
                        &haystack[pos + 1..pos + last_idx],
                        &needle_lower[1..last_idx],
                    ))
            {
                let before_nl = nl_mask & ((1_u64 << bit) - 1);
                let hit_line = line_no + before_nl.count_ones();
                let hit_line_start = if before_nl != 0 {
                    i + 64 - before_nl.leading_zeros() as usize
                } else {
                    last_nl_end
                };
                if !on_match(pos, hit_line, (pos - hit_line_start) as u32) {
                    return;
                }
            }
            match_mask &= match_mask - 1;
        }
        if nl_mask != 0 {
            line_no += nl_mask.count_ones();
            last_nl_end = i + 64 - nl_mask.leading_zeros() as usize;
        }
        i += 64;
    }
    scan_matches_ascii_ci_scalar(haystack, needle_lower, i, line_no, last_nl_end, on_match);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_matches_ascii_ci_avx2<F>(
    haystack: &[u8],
    needle_lower: &[u8],
    mut line_no: u32,
    on_match: &mut F,
) where
    F: FnMut(usize, u32, u32) -> bool,
{
    let nlen = needle_lower.len();
    let last_idx = nlen - 1;
    let mid_idx = nlen / 2;
    let has_mid = nlen >= 3;
    let f = needle_lower[0];
    let m = needle_lower[mid_idx];
    let l = needle_lower[last_idx];
    let f_alpha = f.is_ascii_lowercase();
    let m_alpha = m.is_ascii_lowercase();
    let l_alpha = l.is_ascii_lowercase();

    let mask20 = _mm256_set1_epi8(0x20_u8 as i8);
    let first_v = _mm256_set1_epi8(f as i8);
    let mid_v = _mm256_set1_epi8(m as i8);
    let last_v = _mm256_set1_epi8(l as i8);
    let nl_v = _mm256_set1_epi8(b'\n' as i8);
    let ptr = haystack.as_ptr();
    let limit = haystack.len() - nlen + 1;
    let mut i = 0_usize;
    let mut last_nl_end = 0_usize;

    while i + 32 <= limit {
        // SAFETY: `i + 32 <= limit`.
        let bf_raw = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let nl_mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(bf_raw, nl_v)) as u32;
        let bf = if f_alpha {
            _mm256_or_si256(bf_raw, mask20)
        } else {
            bf_raw
        };
        let mut match_mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(bf, first_v)) as u32;
        if match_mask != 0 && nlen >= 2 {
            let mut bl = unsafe { _mm256_loadu_si256(ptr.add(i + last_idx) as *const __m256i) };
            if l_alpha {
                bl = _mm256_or_si256(bl, mask20);
            }
            match_mask &= _mm256_movemask_epi8(_mm256_cmpeq_epi8(bl, last_v)) as u32;
            if match_mask != 0 && has_mid {
                let mut bm = unsafe { _mm256_loadu_si256(ptr.add(i + mid_idx) as *const __m256i) };
                if m_alpha {
                    bm = _mm256_or_si256(bm, mask20);
                }
                match_mask &= _mm256_movemask_epi8(_mm256_cmpeq_epi8(bm, mid_v)) as u32;
            }
        }
        while match_mask != 0 {
            let bit = match_mask.trailing_zeros() as usize;
            let pos = i + bit;
            if nlen <= 3
                || eq_ascii_ci(
                    &haystack[pos + 1..pos + last_idx],
                    &needle_lower[1..last_idx],
                )
            {
                let before_nl = nl_mask & ((1_u32 << bit) - 1);
                let hit_line = line_no + before_nl.count_ones();
                let hit_line_start = if before_nl != 0 {
                    i + 32 - before_nl.leading_zeros() as usize
                } else {
                    last_nl_end
                };
                if !on_match(pos, hit_line, (pos - hit_line_start) as u32) {
                    return;
                }
            }
            match_mask &= match_mask - 1;
        }
        if nl_mask != 0 {
            line_no += nl_mask.count_ones();
            last_nl_end = i + 32 - nl_mask.leading_zeros() as usize;
        }
        i += 32;
    }
    scan_matches_ascii_ci_scalar(haystack, needle_lower, i, line_no, last_nl_end, on_match);
}

/// Iterates CR/LF-delimited lines in `bytes` using 64B/32B SIMD newline bitmasks (zero per-line `memchr` overhead).
#[inline]
pub fn for_each_line<F>(bytes: &[u8], mut on_line: F) -> u32
where
    F: FnMut(&[u8]),
{
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512bw") && bytes.len() >= 64 {
            // SAFETY: AVX-512BW verified above.
            return unsafe { for_each_line_avx512(bytes, &mut on_line) };
        }
        if is_x86_feature_detected!("avx2") && bytes.len() >= 32 {
            // SAFETY: AVX2 verified above.
            return unsafe { for_each_line_avx2(bytes, &mut on_line) };
        }
    }
    for_each_line_scalar(bytes, 0, 0, 0, &mut on_line)
}

#[inline]
fn for_each_line_scalar<F>(
    bytes: &[u8],
    mut line_start: usize,
    start: usize,
    mut nl_count: u32,
    on_line: &mut F,
) -> u32
where
    F: FnMut(&[u8]),
{
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            nl_count += 1;
            let mut end = i;
            if end > line_start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            on_line(&bytes[line_start..end]);
            line_start = i + 1;
        }
        i += 1;
    }
    if line_start < bytes.len() {
        let mut end = bytes.len();
        if end > line_start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        on_line(&bytes[line_start..end]);
    }
    nl_count
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn for_each_line_avx512<F>(bytes: &[u8], on_line: &mut F) -> u32
where
    F: FnMut(&[u8]),
{
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let nl_v = _mm512_set1_epi8(b'\n' as i8);
    let mut i = 0_usize;
    let mut line_start = 0_usize;
    let mut nl_count = 0_u32;
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let mut mask = _mm512_cmpeq_epi8_mask(v, nl_v);
        nl_count += mask.count_ones();
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let nl_pos = i + bit;
            let mut end = nl_pos;
            if end > line_start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            on_line(&bytes[line_start..end]);
            line_start = nl_pos + 1;
            mask &= mask - 1;
        }
        i += 64;
    }
    for_each_line_scalar(bytes, line_start, i, nl_count, on_line)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn for_each_line_avx2<F>(bytes: &[u8], on_line: &mut F) -> u32
where
    F: FnMut(&[u8]),
{
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let nl_v = _mm256_set1_epi8(b'\n' as i8);
    let mut i = 0_usize;
    let mut line_start = 0_usize;
    let mut nl_count = 0_u32;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let mut mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, nl_v)) as u32;
        nl_count += mask.count_ones();
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let nl_pos = i + bit;
            let mut end = nl_pos;
            if end > line_start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
            on_line(&bytes[line_start..end]);
            line_start = nl_pos + 1;
            mask &= mask - 1;
        }
        i += 32;
    }
    for_each_line_scalar(bytes, line_start, i, nl_count, on_line)
}
