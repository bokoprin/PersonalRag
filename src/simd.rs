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
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len`.
        let v = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let mask = _mm512_cmpeq_epi8_mask(v, target);
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 64;
    }
    haystack[i..].iter().position(|&b| b == needle).map(|p| i + p)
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
    haystack[i..].iter().position(|&b| b == needle).map(|p| i + p)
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
    while i + 64 <= limit {
        // SAFETY: `i + 64 <= limit` implies `i + last_idx + 64 <= haystack.len()`.
        let block_first = unsafe { _mm512_loadu_si512(ptr.add(i) as *const __m512i) };
        let block_last = unsafe { _mm512_loadu_si512(ptr.add(i + last_idx) as *const __m512i) };
        let mut mask =
            _mm512_cmpeq_epi8_mask(block_first, first_v) & _mm512_cmpeq_epi8_mask(block_last, last_v);
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let pos = i + bit;
            if &haystack[pos..pos + nlen] == needle {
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
            if &haystack[pos..pos + nlen] == needle {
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

#[inline]
fn memchr_ascii_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    let upper = lower.to_ascii_uppercase();
    haystack.iter().position(|&b| b == lower || b == upper)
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
            if eq_ascii_ci(&haystack[pos..pos + nlen], needle_lower) {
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
            if eq_ascii_ci(&haystack[pos..pos + nlen], needle_lower) {
                return Some(pos);
            }
            mask &= mask - 1;
        }
        i += 32;
    }
    memmem_ascii_ci_scalar(haystack, needle_lower, i)
}
