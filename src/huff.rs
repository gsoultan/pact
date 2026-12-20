//! Canonical Huffman coding for literals, in four independent streams.
//!
//! Codes are at most 11 bits, so the decoder resolves each symbol with one
//! lookup in a 2048-entry table, and the four streams run in parallel.
//!
//! Section layout:
//!
//! ```text
//! u8 mode: 0 raw, 1 rle, 4 huffman
//! huffman: u8 max symbol, code lengths as nibbles (low nibble first),
//!          4 x u32 stream lengths, 4 backward bit streams
//! ```
//!
//! Stream `j` holds symbols `j*q .. min((j+1)*q, n)` with `q = ceil(n/4)`.

use crate::Error;
use crate::bitio::{BackBits, BitWriter, Short};

pub(crate) const MODE_RAW: u8 = 0;
pub(crate) const MODE_RLE: u8 = 1;
pub(crate) const MODE_HUFF: u8 = 4;

/// Longest code, in bits.
const MAX_LEN: u32 = 11;
const LUT_SIZE: usize = 1 << MAX_LEN;
/// Sections shorter than this are stored raw.
const MIN_HUFF: usize = 64;

/// Fills `lens` with Huffman code lengths for `counts`, none longer than
/// `MAX_LEN`. At least two symbols must be present.
fn code_lengths(counts: &[u32; 256], lens: &mut [u8; 256]) {
    let mut c = *counts;
    loop {
        // Two-queue construction over leaves sorted by count.
        let mut leaves: Vec<(u32, u16)> = (0..256)
            .filter(|&s| c[s] > 0)
            .map(|s| (c[s], s as u16))
            .collect();
        leaves.sort_unstable();
        let nl = leaves.len();
        // Nodes 0..nl are leaves (in sorted order), nl.. are internal.
        let mut weight = vec![0u64; 2 * nl];
        let mut parent = vec![0usize; 2 * nl];
        for (i, &(w, _)) in leaves.iter().enumerate() {
            weight[i] = w as u64;
        }
        let (mut li, mut ii, mut next) = (0usize, nl, nl);
        let pick = |li: &mut usize, ii: &mut usize, next: usize, weight: &[u64]| {
            if *li < nl && (*ii >= next || weight[*li] <= weight[*ii]) {
                *li += 1;
                *li - 1
            } else {
                *ii += 1;
                *ii - 1
            }
        };
        while next < 2 * nl - 1 {
            let a = pick(&mut li, &mut ii, next, &weight);
            let b = pick(&mut li, &mut ii, next, &weight);
            weight[next] = weight[a] + weight[b];
            parent[a] = next;
            parent[b] = next;
            next += 1;
        }
        // Depths: root is the last node.
        let root = 2 * nl - 2;
        let mut depth = vec![0u32; 2 * nl - 1];
        for i in (0..root).rev() {
            depth[i] = depth[parent[i]] + 1;
        }
        let max = (0..nl).map(|i| depth[i]).max().unwrap_or(0);
        if max <= MAX_LEN {
            lens.fill(0);
            for (i, &(_, s)) in leaves.iter().enumerate() {
                lens[s as usize] = depth[i] as u8;
            }
            return;
        }
        // Too deep: flatten the counts and try again.
        for x in c.iter_mut().filter(|x| **x > 0) {
            *x = (*x).div_ceil(2);
        }
    }
}

/// Canonical codes from lengths: shorter codes first, then by symbol.
fn canonical(lens: &[u8; 256], codes: &mut [u16; 256]) {
    let mut count = [0u32; MAX_LEN as usize + 2];
    for &l in lens.iter() {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; MAX_LEN as usize + 2];
    let mut code = 0u32;
    for l in 1..=MAX_LEN as usize {
        code = (code + count[l - 1]) << 1;
        next[l] = code;
    }
    for s in 0..256 {
        let l = lens[s] as usize;
        if l > 0 {
            codes[s] = next[l] as u16;
            next[l] += 1;
        }
    }
}

/// Encodes literal sections. Reuse one to keep its buffers.
pub(crate) struct LitEncoder {
    counts: [u32; 256],
    lens: [u8; 256],
    codes: [u16; 256],
}

impl Default for LitEncoder {
    fn default() -> Self {
        LitEncoder {
            counts: [0; 256],
            lens: [0; 256],
            codes: [0; 256],
        }
    }
}

impl LitEncoder {
    /// Appends a section for `syms` to `dst`.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, syms: &[u8]) {
        let n = syms.len();
        if n == 0 {
            dst.push(MODE_RAW);
            return;
        }
        self.counts.fill(0);
        for &s in syms {
            self.counts[s as usize] += 1;
        }
        if self.counts[syms[0] as usize] as usize == n {
            dst.extend_from_slice(&[MODE_RLE, syms[0]]);
            return;
        }
        if n < MIN_HUFF {
            dst.push(MODE_RAW);
            dst.extend_from_slice(syms);
            return;
        }
        code_lengths(&self.counts, &mut self.lens);
        canonical(&self.lens, &mut self.codes);
        let max_sym = self.lens.iter().rposition(|&l| l > 0).unwrap();

        let start = dst.len();
        dst.push(MODE_HUFF);
        dst.push(max_sym as u8);
        for pair in self.lens[..=max_sym].chunks(2) {
            dst.push(pair[0] | pair.get(1).map_or(0, |h| h << 4));
        }
        let lens_at = dst.len();
        dst.extend_from_slice(&[0; 16]);
        let q = n.div_ceil(4);
        for j in 0..4 {
            let part = &syms[(j * q).min(n)..((j + 1) * q).min(n)];
            let s0 = dst.len();
            let mut w = BitWriter::new(dst);
            for &s in part.iter().rev() {
                w.write(self.codes[s as usize] as u32, self.lens[s as usize] as u32);
            }
            w.close();
            let l = (dst.len() - s0) as u32;
            dst[lens_at + 4 * j..lens_at + 4 * j + 4].copy_from_slice(&l.to_le_bytes());
        }
        if dst.len() - start > n {
            dst.truncate(start);
            dst.push(MODE_RAW);
            dst.extend_from_slice(syms);
        }
    }
}

/// One table entry: the symbol and its code length.
#[derive(Clone, Copy, Default)]
struct Entry {
    sym: u8,
    len: u8,
}

/// Decodes literal sections. Reuse one to keep its table.
pub(crate) struct LitDecoder {
    lut: Box<[Entry; LUT_SIZE]>,
}

impl Default for LitDecoder {
    fn default() -> Self {
        LitDecoder {
            lut: Box::new([Entry::default(); LUT_SIZE]),
        }
    }
}

const SHIFT: u32 = 64 - MAX_LEN;

impl LitDecoder {
    /// Reads a section of exactly `out.len()` symbols into `out` and returns
    /// the bytes of `src` it used.
    pub(crate) fn decode(&mut self, out: &mut [u8], src: &[u8]) -> Result<usize, Error> {
        let n = out.len();
        match *src.first().ok_or(Error::Corrupt)? {
            MODE_RAW => {
                out.copy_from_slice(src.get(1..1 + n).ok_or(Error::Corrupt)?);
                return Ok(1 + n);
            }
            MODE_RLE => {
                out.fill(*src.get(1).ok_or(Error::Corrupt)?);
                return Ok(2);
            }
            MODE_HUFF if n >= MIN_HUFF => {}
            _ => return Err(Error::Corrupt),
        }
        let max_sym = *src.get(1).ok_or(Error::Corrupt)? as usize;
        let nb = (max_sym + 2) / 2;
        let packed = src.get(2..2 + nb).ok_or(Error::Corrupt)?;
        let mut lens = [0u8; 256];
        for s in 0..=max_sym {
            lens[s] = (packed[s / 2] >> (4 * (s & 1))) & 15;
        }
        // The code must be complete: lengths fill the table exactly.
        let mut kraft = 0u32;
        for &l in &lens[..=max_sym] {
            if l as u32 > MAX_LEN {
                return Err(Error::Corrupt);
            }
            if l > 0 {
                kraft += 1 << (MAX_LEN - l as u32);
            }
        }
        if kraft != LUT_SIZE as u32 {
            return Err(Error::Corrupt);
        }
        let mut codes = [0u16; 256];
        canonical(&lens, &mut codes);
        for s in 0..=max_sym {
            let l = lens[s] as u32;
            if l > 0 {
                let lo = (codes[s] as usize) << (MAX_LEN - l);
                let hi = lo + (1 << (MAX_LEN - l));
                self.lut[lo..hi].fill(Entry {
                    sym: s as u8,
                    len: l as u8,
                });
            }
        }

        let mut p = 2 + nb;
        let sizes = src.get(p..p + 16).ok_or(Error::Corrupt)?;
        p += 16;
        let mut streams: [&[u8]; 4] = [&[]; 4];
        for (j, s) in streams.iter_mut().enumerate() {
            let l = u32::from_le_bytes(sizes[4 * j..4 * j + 4].try_into().unwrap()) as usize;
            *s = src.get(p..p + l).ok_or(Error::Corrupt)?;
            p += l;
        }
        let mut shorts: [Short; 4] = [[0; 8]; 4];
        let [h0, h1, h2, h3] = &mut shorts;
        let mut rs = [
            BackBits::new(streams[0], h0)?,
            BackBits::new(streams[1], h1)?,
            BackBits::new(streams[2], h2)?,
            BackBits::new(streams[3], h3)?,
        ];
        let lut = &*self.lut;
        let q = n.div_ceil(4);
        let (o0, rest) = out.split_at_mut(q);
        let (o1, rest) = rest.split_at_mut(q);
        let (o2, o3) = rest.split_at_mut(q);
        let short = o3.len();

        // Four symbols per lane per refill: 4 * 11 bits fit in 57. A symbol
        // takes at most 11 bits, so the lane with the fewest bits left bounds
        // how many rounds can run without checks.
        let mut i = 0;
        loop {
            let left = rs.iter().map(|r| r.remaining()).min().unwrap_or(0);
            let rounds = ((left.max(0) as usize) / (4 * MAX_LEN as usize)).min((short - i) / 4);
            if rounds == 0 {
                break;
            }
            for _ in 0..rounds {
                let [r0, r1, r2, r3] = &mut rs;
                let d0: &mut [u8; 4] = (&mut o0[i..i + 4]).try_into().unwrap();
                let d1: &mut [u8; 4] = (&mut o1[i..i + 4]).try_into().unwrap();
                let d2: &mut [u8; 4] = (&mut o2[i..i + 4]).try_into().unwrap();
                let d3: &mut [u8; 4] = (&mut o3[i..i + 4]).try_into().unwrap();
                r0.refill();
                r1.refill();
                r2.refill();
                r3.refill();
                for k in 0..4 {
                    let e = lut[r0.peek(SHIFT) as usize];
                    d0[k] = e.sym;
                    r0.skip(e.len as u32);
                    let e = lut[r1.peek(SHIFT) as usize];
                    d1[k] = e.sym;
                    r1.skip(e.len as u32);
                    let e = lut[r2.peek(SHIFT) as usize];
                    d2[k] = e.sym;
                    r2.skip(e.len as u32);
                    let e = lut[r3.peek(SHIFT) as usize];
                    d3[k] = e.sym;
                    r3.skip(e.len as u32);
                }
                i += 4;
            }
        }
        // The rest, one symbol at a time with checks.
        for (r, o) in rs.iter_mut().zip([o0, o1, o2, o3]) {
            for x in o[i..].iter_mut() {
                r.refill();
                let e = lut[r.peek(SHIFT) as usize];
                if e.len as isize > r.remaining() {
                    return Err(Error::Corrupt);
                }
                *x = e.sym;
                r.skip(e.len as u32);
            }
            if r.remaining() != 0 {
                return Err(Error::Corrupt);
            }
        }
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    fn round_trip(syms: &[u8]) -> usize {
        let mut e = LitEncoder::default();
        let mut enc = Vec::new();
        e.encode(&mut enc, syms);
        let mut d = LitDecoder::default();
        let mut out = vec![0; syms.len()];
        let used = d.decode(&mut out, &enc).expect("decode");
        assert_eq!(used, enc.len());
        assert_eq!(out, syms);
        enc.len()
    }

    #[test]
    fn round_trips() {
        let mut r = Rng::new(1);
        for n in [0usize, 1, 2, 31, 63, 64, 65, 67, 100, 1000, 4096, 100_000] {
            for alpha in [1u32, 2, 3, 16, 64, 256] {
                let syms: Vec<u8> = (0..n)
                    .map(|_| (r.exp() * alpha as f64 / 4.0).min(alpha as f64 - 1.0) as u8)
                    .collect();
                round_trip(&syms);
            }
        }
    }

    #[test]
    fn deep_trees_are_limited() {
        // Fibonacci counts force a very deep tree before limiting.
        let mut syms = Vec::new();
        let (mut a, mut b) = (1u32, 1u32);
        for s in 0..30u8 {
            syms.extend(std::iter::repeat_n(s, a as usize));
            (a, b) = (b, a + b);
            if a > 200_000 {
                break;
            }
        }
        round_trip(&syms);
    }

    #[test]
    fn near_entropy() {
        let mut r = Rng::new(3);
        let syms: Vec<u8> = (0..100_000).map(|_| r.below(16) as u8).collect();
        // 4 bits a symbol: 50,000 bytes.
        assert!(round_trip(&syms) <= 50_000 * 101 / 100);
    }

    #[test]
    fn garbage_never_panics() {
        let mut r = Rng::new(9);
        let mut e = LitEncoder::default();
        let mut seed = Vec::new();
        e.encode(
            &mut seed,
            &b"hello hello hello hello hello hello hello".repeat(3),
        );
        let mut d = LitDecoder::default();
        for _ in 0..200_000 {
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                let at = r.below(src.len() as u32) as usize;
                src[at] = r.next() as u8;
            }
            let mut out = vec![0; 64 + r.below(200) as usize];
            let _ = d.decode(&mut out, &src);
        }
    }
}
