//! Takes long repeats out of a block before it is sorted.
//!
//! Sorting and coding a repeat takes as much time as new text. So where the
//! text goes on for `min` bytes or more as it did after the last place with
//! the same four bytes before it, the repeat is replaced by the byte [`ESC`]
//! and its length. The decoder keeps the same table of places and needs no
//! distance.
//!
//! Taking out short repeats can cost more than it saves: the sort would put
//! them next to each other, where they code to very little. So that is done
//! only where it leaves much less to do and the repeats are long on average.

/// The shortest repeats worth taking out where most of a block is repeats, and
/// where it is not.
pub(crate) const SHORT: usize = 32;
pub(crate) const LONG: usize = 128;
/// Starts a repeat, or stands for itself if [`SELF`] follows.
const ESC: u8 = 0xF2;
const SELF: u8 = 0xFF;
/// A length is `min` plus one byte if that is below this. Otherwise the byte
/// has the high bits of what is left, and the low ones follow.
const WIDE: usize = 0x80;
/// The longest repeat is `min` plus this.
const MOST: usize = WIDE + (0x7E << 8 | 0xFF);
const TABLE_BITS: u32 = 17;

/// Finds repeats. Keeps its table between blocks.
#[derive(Default)]
pub(crate) struct Lzp {
    /// The last place with a hash of the four bytes before it, or 0.
    table: Vec<u32>,
}

#[inline(always)]
fn hash(b: &[u8; 4]) -> usize {
    (u32::from_le_bytes(*b).wrapping_mul(0x9E37_79B1) >> (32 - TABLE_BITS)) as usize
}

/// How many bytes from `a` and from `b` on are the same; `a < b`.
fn same(s: &[u8], a: usize, b: usize) -> usize {
    let (x, y) = (&s[a..], &s[b..]);
    let mut n = 0;
    while let (Some(p), Some(q)) = (x.get(n..n + 8), y.get(n..n + 8)) {
        let d =
            u64::from_le_bytes(p.try_into().unwrap()) ^ u64::from_le_bytes(q.try_into().unwrap());
        if d != 0 {
            return n + d.trailing_zeros() as usize / 8;
        }
        n += 8;
    }
    n + x[n..]
        .iter()
        .zip(&y[n..])
        .take_while(|(p, q)| p == q)
        .count()
}

impl Lzp {
    fn clear(&mut self) -> &mut [u32; 1 << TABLE_BITS] {
        self.table.clear();
        self.table.resize(1 << TABLE_BITS, 0);
        self.table.first_chunk_mut().unwrap()
    }

    /// Writes `src` without its repeats to `out`, which is as long as `src`.
    /// Returns how much it wrote and the shortest repeat it took out, or None
    /// if that saves too little to bother.
    pub(crate) fn encode(&mut self, src: &[u8], out: &mut [u8]) -> Option<(usize, usize)> {
        let n = src.len();
        let short = self.take_out(src, out, SHORT, n / 5 * 2);
        if let Some((len, _)) = short.filter(|&(len, repeats)| n - len >= 72 * repeats) {
            return Some((len, SHORT));
        }
        let (len, _) = self.take_out(src, out, LONG, n - n / 64)?;
        Some((len, LONG))
    }

    /// Takes out repeats of `min` bytes and more. Returns the length of what
    /// it wrote and the number of repeats, or None if that is over `most`.
    fn take_out(
        &mut self,
        src: &[u8],
        out: &mut [u8],
        min: usize,
        most: usize,
    ) -> Option<(usize, usize)> {
        let n = src.len();
        if n < 4 * LONG || out.len() < n {
            return None;
        }
        // What one step writes at most; `most` is this far below `n`.
        let most = most.min(n - 3);
        let table = self.clear();
        out[..4].copy_from_slice(&src[..4]);
        let (mut i, mut o) = (4, 4);
        let mut repeats = 0;
        while i < n {
            if o > most - 3 {
                return None;
            }
            let slot = &mut table[hash(src[i - 4..i].try_into().unwrap())];
            let from = *slot as usize;
            *slot = i as u32;
            if from > 0
                && i + min <= n
                && src[from + min - 8..from + min] == src[i + min - 8..i + min]
            {
                let len = same(src, from, i).min(min + MOST);
                if len >= min {
                    repeats += 1;
                    out[o] = ESC;
                    let code = len - min;
                    if code < WIDE {
                        out[o + 1] = code as u8;
                        o += 2;
                    } else {
                        let code = code - WIDE;
                        out[o + 1] = (WIDE | code >> 8) as u8;
                        out[o + 2] = code as u8;
                        o += 3;
                    }
                    i += len;
                    continue;
                }
            }
            let c = src[i];
            out[o] = c;
            (i, o) = (i + 1, o + 1);
            if c == ESC {
                out[o] = SELF;
                o += 1;
            }
        }
        Some((o, repeats))
    }

    /// Fills `out` from what [`Lzp::encode`] made of it, taking out repeats
    /// from `min` bytes. Returns false if `src` is malformed.
    pub(crate) fn decode(&mut self, src: &[u8], min: usize, out: &mut [u8]) -> bool {
        let n = out.len();
        if src.len() < 4 || n < 4 {
            return false;
        }
        let table = self.clear();
        out[..4].copy_from_slice(&src[..4]);
        let (mut i, mut o) = (4, 4);
        while o < n {
            let Some(&c) = src.get(i) else {
                return false;
            };
            i += 1;
            let slot = &mut table[hash(out[o - 4..o].try_into().unwrap())];
            let from = *slot as usize;
            *slot = o as u32;
            if c != ESC {
                out[o] = c;
                o += 1;
                continue;
            }
            let Some(&code) = src.get(i) else {
                return false;
            };
            i += 1;
            if code == SELF {
                out[o] = c;
                o += 1;
                continue;
            }
            let mut len = min + code as usize;
            if code as usize >= WIDE {
                let Some(&low) = src.get(i) else {
                    return false;
                };
                i += 1;
                len = min + WIDE + ((code as usize - WIDE) << 8 | low as usize);
            }
            if from == 0 || len > n - o {
                return false;
            }
            if from + len <= o {
                out.copy_within(from..from + len, o);
            } else {
                for k in 0..len {
                    out[o + k] = out[from + k];
                }
            }
            o += len;
        }
        i == src.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    #[test]
    fn round_trips() {
        let mut r = Rng::new(51);
        let (mut a, mut b) = (Lzp::default(), Lzp::default());
        let mut taken = 0;
        for i in 0..200 {
            let n = 1 + r.below(if i % 10 == 0 { 200_000 } else { 5000 }) as usize;
            let mut s: Vec<u8> = Vec::new();
            while s.len() < n {
                let back = r.below(s.len() as u32 + 1) as usize;
                if back > 0 && r.below(3) > 0 {
                    let len = match r.below(20) {
                        0 => SHORT + MOST - 2 + r.below(5) as usize,
                        1 => SHORT + WIDE - 2 + r.below(5) as usize,
                        _ => r.below(300) as usize,
                    };
                    let from = s.len() - back;
                    (from..from + len).for_each(|k| s.push(s[k]));
                } else {
                    s.extend((0..r.below(200)).map(|_| match r.below(9) {
                        0 => ESC,
                        1 => SELF,
                        _ => r.next() as u8,
                    }));
                }
            }
            let mut out = vec![0; s.len()];
            for min in [SHORT, LONG] {
                let Some((k, _)) = a.take_out(&s, &mut out, min, s.len()) else {
                    continue;
                };
                taken += 1;
                let mut back = vec![1; s.len()];
                assert!(b.decode(&out[..k], min, &mut back));
                assert!(back == s);
                assert!(!b.decode(&out[..k - 1], min, &mut back));
                assert!(!b.decode(&out[..k], min, &mut vec![0; s.len() + 1]));
                // Anything else must not panic.
                for _ in 0..5 {
                    let at = r.below(k as u32) as usize;
                    out[at] = r.next() as u8;
                    let _ = b.decode(&out[..k], min, &mut back);
                }
            }
        }
        assert!(taken > 50, "{taken}");
    }
}
