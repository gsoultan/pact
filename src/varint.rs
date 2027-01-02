//! Unsigned LEB128, as Go's encoding/binary writes it.

pub(crate) fn put(dst: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        dst.push(v as u8 | 0x80);
        v >>= 7;
    }
    dst.push(v as u8);
}

/// Writes `v` at `dst[at..]` and returns where it ends.
pub(crate) fn set(dst: &mut [u8], mut at: usize, mut v: u64) -> usize {
    while v >= 0x80 {
        dst[at] = v as u8 | 0x80;
        v >>= 7;
        at += 1;
    }
    dst[at] = v as u8;
    at + 1
}

/// How many bytes `v` takes.
pub(crate) fn len(v: u64) -> usize {
    (64 - (v | 1).leading_zeros()).div_ceil(7) as usize
}

/// Returns the value and the bytes it used, or None if `src` ends first or
/// the value overflows 64 bits.
pub(crate) fn get(src: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, &b) in src.iter().enumerate().take(10) {
        if i == 9 && b > 1 {
            return None;
        }
        v |= ((b & 0x7f) as u64) << (7 * i);
        if b < 0x80 {
            return Some((v, i + 1));
        }
    }
    None
}
