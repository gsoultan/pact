//! Canonical Huffman coding for byte sections: literals, commands, lengths
//! and offset symbols.
//!
//! Codes are at most 11 bits. A section of 1024 symbols or more is cut into
//! eight streams and a shorter one into two, so the decoder always has several
//! symbols in flight. When the codes are short, the decoder resolves two
//! symbols with one lookup.
//!
//! Section layout:
//!
//! ```text
//! u8 mode: 0 raw, 1 one repeated byte, 2 huffman, 3 huffman with the lengths
//!          of the last mode 2 section of the same kind
//! mode 2:     code lengths (see `write_lengths`)
//! mode 2, 3:  u16 x (streams - 1) stream lengths, u24 length of all streams,
//!             the streams
//! ```
//!
//! Stream `j` of `s` holds symbols `j*q .. min((j+1)*q, n)`, `q = ceil(n/s)`.
//! Every stream is backward: the encoder writes the last symbol first and
//! ends with a 1 bit, and the decoder starts at that mark. A code is written
//! so that the decoder meets its most significant bit first.

use crate::Error;
use crate::bitio::BitWriter;

const MODE_RAW: u8 = 0;
const MODE_RLE: u8 = 1;
const MODE_HUFF: u8 = 2;
const MODE_REPEAT: u8 = 3;

/// Longest code, in bits.
const MAX_LEN: u32 = 11;
const LUT_SIZE: usize = 1 << MAX_LEN;
const LUT_SHIFT: u32 = 64 - MAX_LEN;
/// Sections shorter than this are stored raw.
const MIN_HUFF: usize = 32;
/// Sections from this size on use eight streams.
const MANY_FROM: usize = 1024;
const MANY: usize = 8;
const FEW: usize = 2;
/// Lookups of one stream between refills: 5 * 11 bits fit in 56.
const PER_REFILL: usize = 5;
/// The largest section, which bounds a stream length to 16 bits.
pub(crate) const MAX_SECTION: usize = 1 << 18;

/// Code lengths for `counts`, none above [`MAX_LEN`]. Returns the total size
/// of the coded symbols in bits. At least two symbols must be present.
fn code_lengths(counts: &[u32; 256], lens: &mut [u8; 256]) -> u64 {
    // Present symbols sorted by count, as count << 8 | symbol.
    let mut leaf = [0u64; 256];
    let mut n = 0;
    for (s, &c) in counts.iter().enumerate() {
        leaf[n] = (c as u64) << 8 | s as u64;
        n += (c > 0) as usize;
    }
    let leaf = &mut leaf[..n];
    leaf.sort_unstable();

    // Two-queue tree: inner nodes come out in order of weight.
    let mut weight = [0u64; 256];
    let mut leaf_parent = [0u8; 256];
    let mut inner_parent = [0u8; 256];
    let (mut li, mut ii) = (0, 0);
    for next in 0..n - 1 {
        for _ in 0..2 {
            if ii >= next || (li < n && leaf[li] >> 8 <= weight[ii]) {
                weight[next] += leaf[li] >> 8;
                leaf_parent[li] = next as u8;
                li += 1;
            } else {
                weight[next] += weight[ii];
                inner_parent[ii] = next as u8;
                ii += 1;
            }
        }
    }
    // Depths from the root down; count how many leaves each length gets.
    let mut depth = [0u8; 256];
    for i in (0..n - 2).rev() {
        depth[i] = depth[inner_parent[i] as usize] + 1;
    }
    let mut per_len = [0u32; 256];
    for &p in &leaf_parent[..n] {
        per_len[depth[p as usize] as usize + 1] += 1;
    }
    // Cut codes that are too long, then lengthen the cheapest shorter codes
    // until the code is complete again.
    let max = MAX_LEN as usize;
    let mut kraft = 0i64;
    for l in max + 1..256 {
        per_len[max] += per_len[l];
    }
    for (l, &c) in per_len[..=max].iter().enumerate().skip(1) {
        kraft += (c as i64) << (max - l);
    }
    let mut over = kraft - LUT_SIZE as i64;
    while over > 0 {
        // Take one code of the longest length below the limit and split it.
        let l = (1..max).rev().find(|&l| per_len[l] > 0).unwrap();
        per_len[l] -= 1;
        per_len[l + 1] += 1;
        over -= 1 << (max - l - 1);
    }
    while over < 0 {
        // The last split freed too much: shorten a code that fits the gap.
        let l = (2..=max)
            .find(|&l| per_len[l] > 0 && (1i64 << (max - l)) <= -over)
            .unwrap();
        per_len[l] -= 1;
        per_len[l - 1] += 1;
        over += 1 << (max - l);
    }
    // The rarest symbols get the longest codes.
    lens.fill(0);
    let mut bits = 0;
    let mut i = 0;
    for l in (1..=max).rev() {
        for &x in &leaf[i..i + per_len[l] as usize] {
            lens[(x & 255) as usize] = l as u8;
            bits += (x >> 8) * l as u64;
        }
        i += per_len[l] as usize;
    }
    bits
}

/// Canonical codes: longer codes take the lower values, ties go by symbol.
/// `f(symbol, length, code)` is called for each symbol, in order of code.
#[inline(always)]
fn canonical(lens: &[u8], max_len: u32, mut f: impl FnMut(usize, u32, u32)) {
    let mut start = [0u16; 17];
    for &l in lens {
        start[l as usize] += 1;
    }
    // start[l] becomes where symbols of length l begin in the sorted list.
    let mut order = [0u8; 256];
    let mut at = 0;
    for l in (1..=max_len as usize).rev() {
        let c = start[l];
        start[l] = at;
        at += c;
    }
    for (s, &l) in lens.iter().enumerate() {
        if l > 0 {
            order[start[l as usize] as usize & 255] = s as u8;
            start[l as usize] += 1;
        }
    }
    let mut code = 0u32; // scaled to max_len bits
    for &s in &order[..at as usize] {
        let l = lens[s as usize] as u32;
        f(s as usize, l, code >> (max_len - l));
        code += 1 << (max_len - l);
    }
}

// Code lengths are written as symbols of a small code of their own: 0 to 11
// are lengths, 12 and 13 are runs of absent symbols.
const PRE_SYMS: usize = 14;
const PRE_MAX: u32 = 7;
const RUN_SHORT: usize = 12; // 2 to 9, 3 bits
const RUN_LONG: usize = 13; // 10 to 137, 7 bits

/// Writes the lengths of symbols `0..=max`: u8 `max`, u8 byte length of the
/// rest, then a forward LSB-first bit stream: 14 pre-code lengths of 3 bits,
/// then the coded lengths and runs.
fn write_lengths(dst: &mut Vec<u8>, lens: &[u8; 256]) {
    let max = lens.iter().rposition(|&l| l > 0).unwrap();
    // Gather symbols first, as symbol | extra << 8.
    let mut syms = [0u16; 256];
    let mut n = 0;
    let mut counts = [0u32; 256];
    let mut s = 0;
    while s <= max {
        let l = lens[s];
        let mut run = 1;
        while l == 0 && run < 137 && lens[s + run] == 0 {
            run += 1; // lens[max] > 0 ends every run
        }
        let v = match (l, run) {
            (0, 10..) => RUN_LONG | (run - 10) << 8,
            (0, 2..) => RUN_SHORT | (run - 2) << 8,
            _ => l as usize,
        };
        syms[n] = v as u16;
        counts[v & 255] += 1;
        n += 1;
        s += run;
    }
    let mut pre = [0u8; PRE_SYMS];
    small_lengths(&counts, &mut pre);
    let mut codes = [0u32; PRE_SYMS];
    canonical(&pre, PRE_MAX, |s, l, c| {
        codes[s] = c.reverse_bits() >> (32 - l);
    });
    dst.push(max as u8);
    let at = dst.len();
    dst.push(0);
    let mut w = BitWriter::new(dst);
    for &l in &pre {
        w.write(l as u32, 3);
    }
    for &v in &syms[..n] {
        let s = (v & 255) as usize;
        w.write(codes[s], pre[s] as u32);
        match s {
            RUN_SHORT => w.write((v >> 8) as u32, 3),
            RUN_LONG => w.write((v >> 8) as u32, 7),
            _ => {}
        }
    }
    w.close();
    dst[at] = (dst.len() - at - 1) as u8;
}

/// Lengths of at most [`PRE_MAX`] bits for the pre-code.
fn small_lengths(counts: &[u32; 256], pre: &mut [u8; PRE_SYMS]) {
    let mut c = *counts;
    let present = c.iter().filter(|&&x| x > 0).count();
    if present < 2 {
        // A lone symbol still needs a partner for a complete code.
        let s = c.iter().position(|&x| x > 0).unwrap();
        c[(s + 1) % PRE_SYMS] = 1;
    }
    let mut lens = [0u8; 256];
    loop {
        code_lengths(&c, &mut lens);
        if lens.iter().all(|&l| l as u32 <= PRE_MAX) {
            pre.copy_from_slice(&lens[..PRE_SYMS]);
            return;
        }
        for x in c.iter_mut().filter(|x| **x > 0) {
            *x = (*x).div_ceil(2);
        }
    }
}

/// Reads what [`write_lengths`] wrote. Returns the bytes used. The lengths
/// are checked to form a complete code.
fn read_lengths(src: &[u8], lens: &mut [u8; 256]) -> Result<usize, Error> {
    let (&[max, len], rest) = src.split_first_chunk::<2>().ok_or(Error::Corrupt)?;
    let (max, len) = (max as usize, len as usize);
    let body = rest.get(..len).ok_or(Error::Corrupt)?;
    // A zero-padded copy keeps every load in bounds.
    let mut buf = [0u8; 256 + 8];
    buf[..len].copy_from_slice(body);
    let mut bit = 0usize;
    let peek = |bit: usize| -> u32 {
        let at = (bit >> 3).min(256);
        let w = u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
        (w >> (bit & 7)) as u32
    };
    let mut pre = [0u8; PRE_SYMS];
    for l in &mut pre {
        *l = (peek(bit) & 7) as u8;
        bit += 3;
    }
    if kraft(&pre, PRE_MAX) != 1 << PRE_MAX {
        return Err(Error::Corrupt);
    }
    let mut lut = [0u8; 1 << PRE_MAX]; // symbol | length << 4
    canonical(&pre, PRE_MAX, |s, l, c| {
        let first = (c.reverse_bits() >> (32 - l)) as usize;
        for e in lut[first..].iter_mut().step_by(1 << l) {
            *e = s as u8 | (l as u8) << 4;
        }
    });
    lens.fill(0);
    let mut s = 0;
    while s <= max {
        let w = peek(bit);
        let e = lut[(w & 127) as usize];
        let (v, l) = ((e & 15) as usize, (e >> 4) as u32);
        bit += l as usize;
        match v {
            RUN_SHORT => {
                s += (w >> l & 7) as usize + 2;
                bit += 3;
            }
            RUN_LONG => {
                s += (w >> l & 127) as usize + 10;
                bit += 7;
            }
            _ => {
                lens[s] = v as u8;
                s += 1;
            }
        }
        if bit > len * 8 {
            return Err(Error::Corrupt);
        }
    }
    if s != max + 1 || kraft(lens, MAX_LEN) != LUT_SIZE as u32 {
        return Err(Error::Corrupt);
    }
    Ok(2 + len)
}

fn kraft(lens: &[u8], max_len: u32) -> u32 {
    let mut per_len = [0u32; 256];
    for &l in lens {
        per_len[l as usize] += 1;
    }
    (1..=max_len)
        .map(|l| per_len[l as usize] << (max_len - l))
        .sum()
}

/// Counts bytes with four tables, so runs of one byte do not stall.
#[inline(always)]
pub(crate) fn histogram(syms: &[u8], counts: &mut [u32; 256]) {
    let mut t = [[0u32; 256]; 4];
    let (words, tail) = syms.as_chunks::<8>();
    for w in words {
        let w = u64::from_le_bytes(*w);
        for k in 0..8 {
            t[k & 3][(w >> (8 * k)) as usize & 255] += 1;
        }
    }
    for &s in tail {
        t[0][s as usize] += 1;
    }
    for (s, c) in counts.iter_mut().enumerate() {
        *c = t[0][s] + t[1][s] + t[2][s] + t[3][s];
    }
}

/// About how many bits `syms` take when coded, by their entropy.
pub(crate) fn estimate(syms: &[u8]) -> u64 {
    let mut counts = [0; 256];
    histogram(syms, &mut counts);
    let sum: f32 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| c as f32 * (c as f32).log2())
        .sum();
    let n = syms.len().max(1) as f32;
    (n * n.log2() - sum) as u64
}

/// Whether a sample of `syms` is so close to uniform that coding them would
/// save next to nothing, as with data that is compressed already. Says no to
/// short sections, which cost little to count in full.
pub(crate) fn looks_random(syms: &[u8]) -> bool {
    const RUNS: usize = 16;
    const RUN: usize = 256;
    if syms.len() < 4 * RUNS * RUN {
        return false;
    }
    let mut counts = [0u32; 256];
    for part in syms.chunks_exact(syms.len() / RUNS).take(RUNS) {
        for &s in &part[..RUN] {
            counts[s as usize] += 1;
        }
    }
    // The chi-squared statistic of the sample. It is about 255 for uniform
    // bytes, and above 900 for bytes that coding shrinks by 1/64.
    let n = (RUNS * RUN) as u32;
    let squares: u32 = counts.iter().map(|&c| c * c).sum();
    squares / (n / 256) - n < 400
}

/// Appends a raw section for `syms`.
#[inline(always)]
pub(crate) fn raw(dst: &mut Vec<u8>, syms: &[u8]) {
    dst.push(MODE_RAW);
    dst.extend_from_slice(syms);
}

/// Encodes the sections of one kind. Keep one per kind.
pub(crate) struct Encoder {
    counts: [u32; 256],
    lens: [u8; 256],
    /// The lengths last written, for [`MODE_REPEAT`].
    last: [u8; 256],
    has_last: bool,
    /// The code in the top bits, its length in the low byte.
    codes: [u64; 256],
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder {
            counts: [0; 256],
            lens: [0; 256],
            last: [0; 256],
            has_last: false,
            codes: [0; 256],
        }
    }
}

impl Encoder {
    /// Forgets the last code. Call at the start of each block.
    pub(crate) fn reset(&mut self) {
        self.has_last = false;
    }

    /// Appends a section for `syms`. It is stored raw unless coding saves
    /// more than `len >> min_gain` bytes.
    #[inline(always)]
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, syms: &[u8], min_gain: u32) {
        let n = syms.len();
        debug_assert!(n <= MAX_SECTION);
        if n < MIN_HUFF {
            dst.push(MODE_RAW);
            dst.extend_from_slice(syms);
            return;
        }
        histogram(syms, &mut self.counts);
        if self.counts[syms[0] as usize] as usize == n {
            dst.extend_from_slice(&[MODE_RLE, syms[0]]);
            return;
        }
        let bits = code_lengths(&self.counts, &mut self.lens);
        let streams = if n >= MANY_FROM { MANY } else { FEW };
        let fixed = 4 + 3 * streams as u64; // sizes and end marks
        // Would the last code do as well as a new one and its lengths?
        let mut repeat = false;
        if self.has_last {
            let mut old = 0;
            let mut usable = true;
            for (&c, &l) in self.counts.iter().zip(&self.last) {
                usable &= c == 0 || l > 0;
                old += c as u64 * l as u64;
            }
            repeat = usable && old <= bits + 8 * 40;
            if repeat && old / 8 + fixed + (n as u64 >> min_gain) >= n as u64 {
                repeat = false;
            }
        }
        let start = dst.len();
        if repeat {
            dst.push(MODE_REPEAT);
        } else {
            if bits / 8 + fixed + (n as u64 >> min_gain) >= n as u64 {
                dst.push(MODE_RAW);
                dst.extend_from_slice(syms);
                return;
            }
            dst.push(MODE_HUFF);
            write_lengths(dst, &self.lens);
            if dst.len() - start + (bits / 8 + fixed) as usize >= n {
                dst.truncate(start);
                dst.push(MODE_RAW);
                dst.extend_from_slice(syms);
                return;
            }
            self.last = self.lens;
            self.has_last = true;
            let codes = &mut self.codes;
            canonical(&self.lens, MAX_LEN, |s, l, c| {
                codes[s] = (c as u64) << (64 - l) | l as u64;
            });
        }
        if streams == MANY {
            self.write_streams::<MANY>(dst, syms);
        } else {
            self.write_streams::<FEW>(dst, syms);
        }
    }

    #[inline(always)]
    fn write_streams<const S: usize>(&self, dst: &mut Vec<u8>, syms: &[u8]) {
        let sizes = dst.len();
        dst.resize(sizes + 2 * (S - 1) + 3, 0);
        let first = dst.len();
        let q = syms.len().div_ceil(S);
        let part = |j: usize| &syms[(j * q).min(syms.len())..((j + 1) * q).min(syms.len())];
        for j in (0..S).step_by(2) {
            let at = dst.len();
            let mid = self.write_two(dst, [part(j), part(j + 1)]);
            for (j, l) in [(j, mid - at), (j + 1, dst.len() - mid)] {
                if j < S - 1 {
                    let at = sizes + 2 * j;
                    dst[at..at + 2].copy_from_slice(&(l as u16).to_le_bytes());
                }
            }
        }
        let all = ((dst.len() - first) as u32).to_le_bytes();
        dst[sizes + 2 * (S - 1)..first].copy_from_slice(&all[..3]);
    }

    /// Appends two streams and returns where the second one starts. Each
    /// code waits for the one before it in its stream, so writing two at once
    /// takes little longer than one.
    #[inline(always)]
    fn write_two(&self, dst: &mut Vec<u8>, syms: [&[u8]; 2]) -> usize {
        // At most 11 bits a symbol, an end mark, and room for a whole word.
        let room = syms.map(|s| s.len() * MAX_LEN as usize / 8 + 16);
        dst.reserve(room[0] + room[1]);
        let start = dst.len();
        let (heads, groups): (Vec2<u8>, Vec2<[u8; PER_REFILL]>) = {
            let ((ha, ga), (hb, gb)) = (syms[0].as_rchunks(), syms[1].as_rchunks());
            ([ha, hb], [ga, gb])
        };
        // SAFETY: the bytes after `len` were just reserved, and each stream
        // stays in its room: every group moves its pointer by the whole bytes
        // among at most 55 + 7 bits, and all symbols take at most 11 bits, so
        // every 8-byte store fits. All bytes up to the new length are written.
        unsafe {
            let p = dst.as_mut_ptr().add(start);
            let mut out = [Bits::new(p), Bits::new(p.add(room[0]))];
            let both = groups[0].len().min(groups[1].len());
            let (rest_a, a) = groups[0].split_at(groups[0].len() - both);
            let (rest_b, b) = groups[1].split_at(groups[1].len() - both);
            let [oa, ob] = &mut out;
            for (a, b) in a.iter().zip(b).rev() {
                oa.group(&self.codes, a);
                ob.group(&self.codes, b);
            }
            for (o, (rest, head)) in out.iter_mut().zip([(rest_a, heads[0]), (rest_b, heads[1])]) {
                for g in rest.iter().rev() {
                    o.group(&self.codes, g);
                }
                for &s in head.iter().rev() {
                    o.put(self.codes[s as usize]);
                }
                o.put(1 << 63 | 1);
                o.flush();
            }
            let [a, b] = out.map(|o| o.end());
            let (la, lb) = (
                a.offset_from(p) as usize,
                b.offset_from(p.add(room[0])) as usize,
            );
            p.add(room[0]).copy_to(p.add(la), lb);
            dst.set_len(start + la + lb);
            start + la
        }
    }
}

type Vec2<'a, T> = [&'a [T]; 2];

/// A stream being written.
struct Bits {
    p: *mut u8,
    /// The last bits taken sit at the top.
    acc: u64,
    /// How many of them are not written yet, in the low 6 bits. Lengths pile
    /// up here with the codes above them still attached: that is noise.
    n: u64,
}

impl Bits {
    fn new(p: *mut u8) -> Self {
        Bits { p, acc: 0, n: 0 }
    }

    #[inline(always)]
    fn put(&mut self, code: u64) {
        self.acc = self.acc >> (code & 63) | code;
        self.n = self.n.wrapping_add(code);
    }

    /// # Safety
    /// Eight bytes must be writable at `p`.
    #[inline(always)]
    unsafe fn flush(&mut self) {
        let bits = self.n & 63;
        let w = (self.acc >> 1) >> (63 - bits);
        // SAFETY: the caller vouches for the bytes.
        unsafe {
            self.p.cast::<u64>().write_unaligned(w.to_le());
            self.p = self.p.add((bits >> 3) as usize);
        }
        self.n &= 7;
    }

    /// Writes a group of symbols, last one first.
    ///
    /// # Safety
    /// As for `flush`.
    #[inline(always)]
    unsafe fn group(&mut self, codes: &[u64; 256], g: &[u8; PER_REFILL]) {
        let [e, d, c, b, a] = *g;
        self.put(codes[a as usize]);
        self.put(codes[b as usize]);
        self.put(codes[c as usize]);
        self.put(codes[d as usize]);
        // Up to 62 bits are in use now, and the length in the low bits of
        // this code would overlap them. Those of the others are shifted out
        // of the way.
        let e = codes[e as usize];
        self.acc = self.acc >> (e & 63) | (e & !63);
        self.n = self.n.wrapping_add(e);
        // SAFETY: as the caller promises.
        unsafe { self.flush() }
    }

    /// Where the stream ends once flushed.
    fn end(self) -> *mut u8 {
        self.p.wrapping_add((self.n > 0) as usize)
    }
}

/// One stream being decoded. `bits` holds the unread bits at its top, then a
/// single 1 bit, then zeros, so the bits taken are its trailing zeros.
#[derive(Clone, Copy)]
struct Lane {
    /// Where `bits` was loaded from; the stream continues below it.
    ip: *const u8,
    bits: u64,
    op: *mut u8,
}

impl Lane {
    /// # Safety
    /// Eight bytes must be readable at `ip - (bits taken / 8)`.
    #[inline(always)]
    unsafe fn refill(&mut self) {
        let taken = self.bits.trailing_zeros();
        // SAFETY: the caller vouches for the eight bytes.
        unsafe {
            self.ip = self.ip.sub((taken >> 3) as usize);
            self.bits = (self.ip.cast::<u64>().read_unaligned().to_le() | 1) << (taken & 7);
        }
    }
}

/// Runs `iters` rounds of five lookups on every lane. With `X2` a lookup
/// gives one or two symbols (`table` is `Decoder::x2`), otherwise one
/// (`Decoder::x1`).
///
/// # Safety
/// A round moves each `ip` down by at most 7 bytes and each `op` up by at
/// most 5 (10 with `X2`); all of that must stay inside the input and output,
/// and `table` must have [`LUT_SIZE`] entries.
#[inline(always)]
unsafe fn rounds<const S: usize, const X2: bool>(
    lanes: &mut [Lane; S],
    x1: *const u16,
    x2: *const u32,
    iters: usize,
) {
    let mut s = *lanes;
    // SAFETY: indexes are 11-bit; the caller bounds the pointers.
    unsafe {
        for _ in 0..iters {
            for k in 0..PER_REFILL {
                for l in &mut s {
                    let i = (l.bits >> LUT_SHIFT) as usize;
                    if X2 {
                        let e = *x2.add(i);
                        l.bits <<= e & 63;
                        l.op.cast::<u16>()
                            .write_unaligned(((e >> 16) as u16).to_le());
                        l.op = l.op.add((e >> 8) as u8 as usize);
                    } else {
                        let e = *x1.add(i);
                        l.bits <<= e & 63;
                        *l.op.add(k) = (e >> 8) as u8;
                    }
                }
            }
            for l in &mut s {
                if !X2 {
                    l.op = l.op.add(PER_REFILL);
                }
                l.refill();
            }
        }
    }
    *lanes = s;
}

/// [`rounds`] compiled for CPUs with BMI2.
///
/// # Safety
/// As for [`rounds`], and the CPU must have BMI1, BMI2 and AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "bmi1,bmi2,avx2")]
unsafe fn rounds_bmi2<const S: usize, const X2: bool>(
    lanes: &mut [Lane; S],
    x1: *const u16,
    x2: *const u32,
    iters: usize,
) {
    // SAFETY: same contract.
    unsafe { rounds::<S, X2>(lanes, x1, x2, iters) }
}

/// Decodes the sections of one kind. Keep one per kind.
pub(crate) struct Decoder {
    /// symbol << 8 | length, by the next 11 bits.
    x1: Box<[u16; LUT_SIZE]>,
    /// second symbol << 24 | first symbol << 16 | symbols << 8 | length.
    x2: Box<[u32; LUT_SIZE]>,
    has_code: bool,
    has_x2: bool,
    bmi2: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            x1: Box::new([0; LUT_SIZE]),
            x2: Box::new([0; LUT_SIZE]),
            has_code: false,
            has_x2: false,
            bmi2: crate::cpu::fast_x86(),
        }
    }
}

impl Decoder {
    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.bmi2 = false;
        self
    }

    /// Forgets the last code. Call at the start of each block.
    pub(crate) fn reset(&mut self) {
        self.has_code = false;
    }

    /// Reads a section of `n` symbols that starts at `src[*at]` into the start
    /// of `buf` and moves `at` past it.
    pub(crate) fn decode(
        &mut self,
        buf: &mut [u8],
        n: usize,
        src: &[u8],
        at: &mut usize,
    ) -> Result<(), Error> {
        if let Some(raw) = self.decode_or_borrow(buf, n, src, at)? {
            buf.get_mut(..n).ok_or(Error::Corrupt)?.copy_from_slice(raw);
        }
        Ok(())
    }

    /// Like [`decode`](Self::decode), but a raw section is returned in place
    /// and leaves `buf` alone.
    pub(crate) fn decode_or_borrow<'a>(
        &mut self,
        buf: &mut [u8],
        n: usize,
        src: &'a [u8],
        at: &mut usize,
    ) -> Result<Option<&'a [u8]>, Error> {
        let p = *at;
        let out = buf.get_mut(..n).ok_or(Error::Corrupt)?;
        match *src.get(p).ok_or(Error::Corrupt)? {
            MODE_RAW => {
                *at = p + 1 + n;
                return src.get(p + 1..p + 1 + n).map(Some).ok_or(Error::Corrupt);
            }
            MODE_RLE => {
                *at = p + 2;
                out.fill(*src.get(p + 1).ok_or(Error::Corrupt)?);
                return Ok(None);
            }
            MODE_HUFF if n >= MIN_HUFF => {
                *at = p + 1 + self.read_code(&src[p + 1..])?;
            }
            MODE_REPEAT if n >= MIN_HUFF && self.has_code => *at = p + 1,
            _ => return Err(Error::Corrupt),
        }
        if n >= MANY_FROM {
            self.read_streams::<MANY>(out, src, at)?;
        } else {
            self.read_streams::<FEW>(out, src, at)?;
        }
        Ok(None)
    }

    fn read_code(&mut self, src: &[u8]) -> Result<usize, Error> {
        let mut lens = [0u8; 256];
        let used = read_lengths(src, &mut lens)?;
        let x1 = &mut *self.x1;
        canonical(&lens, MAX_LEN, |s, l, c| {
            let first = (c << (MAX_LEN - l)) as usize;
            x1[first..first + (1 << (MAX_LEN - l))].fill((s << 8) as u16 | l as u16);
        });
        self.has_code = true;
        self.has_x2 = false;
        Ok(used)
    }

    /// Pairs up symbols whose codes fit in one lookup together.
    fn build_x2(&mut self) {
        for (i, x) in self.x2.iter_mut().enumerate() {
            let a = self.x1[i] as u32;
            let la = a & 15;
            let b = self.x1[(i << la) & (LUT_SIZE - 1)] as u32;
            let both = la + (b & 15);
            *x = if both <= MAX_LEN {
                (b >> 8) << 24 | (a >> 8) << 16 | 2 << 8 | both
            } else {
                (a >> 8) << 16 | 1 << 8 | la
            };
        }
        self.has_x2 = true;
    }

    fn read_streams<const S: usize>(
        &mut self,
        out: &mut [u8],
        src: &[u8],
        at: &mut usize,
    ) -> Result<(), Error> {
        let n = out.len();
        let q = n.div_ceil(S);
        let sizes = *at;
        let first = sizes + 2 * (S - 1) + 3;
        let head = src.get(sizes..first).ok_or(Error::Corrupt)?;
        let t = &head[2 * (S - 1)..];
        let all = t[0] as usize | (t[1] as usize) << 8 | (t[2] as usize) << 16;
        let end = first + all;
        *at = end;
        if end > src.len() || first < 8 {
            return Err(Error::Corrupt);
        }
        // Two symbols a lookup pays for its table on long sections of short
        // codes: about 20,000 symbols at 4.5 bits, 8,000 at 3 bits.
        let saved = (11 * n as isize) / 2 - 8 * all as isize;
        if saved > 20_000 && !self.has_x2 {
            self.build_x2();
        }
        let use_x2 = saved > 0 && self.has_x2;

        let base = src.as_ptr();
        let out_base = out.as_mut_ptr();
        let mut starts = [0usize; S];
        let mut lanes = [Lane {
            ip: base,
            bits: 0,
            op: out_base,
        }; S];
        let mut p = first;
        for j in 0..S {
            let len = if j < S - 1 {
                u16::from_le_bytes([head[2 * j], head[2 * j + 1]]) as usize
            } else {
                end.checked_sub(p).ok_or(Error::Corrupt)?
            };
            starts[j] = p;
            p += len;
            if len == 0 || p > end || src[p - 1] == 0 {
                return Err(Error::Corrupt);
            }
            let taken = src[p - 1].leading_zeros() + 1;
            let w = u64::from_le_bytes(src[p - 8..p].try_into().unwrap());
            lanes[j] = Lane {
                // SAFETY: p >= first >= 8 and p <= src.len().
                ip: unsafe { base.add(p - 8) },
                bits: (w | 1) << taken,
                // SAFETY: this is within `out` or one past it.
                op: unsafe { out_base.add((j * q).min(n)) },
            };
        }
        let lane_end = |j: usize| ((j + 1) * q).min(n);
        let step = if use_x2 { 2 * PER_REFILL } else { PER_REFILL };
        let (x1, x2) = (self.x1.as_ptr(), self.x2.as_ptr());
        // Rounds every lane can take without leaving the input or its part
        // of the output.
        let room = |l: &Lane, j: usize| {
            let left = lane_end(j) - (l.op as usize - out_base as usize);
            (left / step).min((l.ip as usize - base as usize) / 7)
        };
        macro_rules! run {
            ($s:expr, $lanes:expr, $iters:expr) => {
                // SAFETY: `room` bounded the rounds, and `bmi2` is set only on
                // CPUs that have it.
                unsafe {
                    match (self.bmi2, use_x2) {
                        #[cfg(target_arch = "x86_64")]
                        (true, true) => rounds_bmi2::<$s, true>($lanes, x1, x2, $iters),
                        #[cfg(target_arch = "x86_64")]
                        (true, false) => rounds_bmi2::<$s, false>($lanes, x1, x2, $iters),
                        (_, true) => rounds::<$s, true>($lanes, x1, x2, $iters),
                        (_, false) => rounds::<$s, false>($lanes, x1, x2, $iters),
                    }
                }
            };
        }
        loop {
            let iters = (0..S).map(|j| room(&lanes[j], j)).min().unwrap_or(0);
            if iters == 0 {
                break;
            }
            run!(S, &mut lanes, iters);
        }
        for (j, lane) in lanes.iter().enumerate() {
            let mut one = [*lane];
            loop {
                let iters = room(&one[0], j);
                if iters == 0 {
                    break;
                }
                run!(1, &mut one, iters);
            }
            let mut l = one[0];
            // Bits of the stream not yet read; negative after garbage.
            let left = |l: &Lane| {
                (l.ip as isize - base as isize - starts[j] as isize) * 8 + 64
                    - l.bits.trailing_zeros() as isize
            };
            let done = l.op as usize - out_base as usize;
            for i in done..lane_end(j) {
                if left(&l) < 0 {
                    return Err(Error::Corrupt);
                }
                // SAFETY: the bits left are not negative, so `ip` less the
                // bytes taken is at least starts[j] - 8, and starts[j] >= 8.
                unsafe { l.refill() };
                let e = self.x1[(l.bits >> LUT_SHIFT) as usize];
                // SAFETY: i < lane_end(j) <= out.len().
                unsafe { *out_base.add(i) = (e >> 8) as u8 };
                l.bits <<= e & 63;
            }
            if left(&l) != 0 {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    fn round_trip(syms: &[u8]) -> usize {
        let mut e = Encoder::default();
        let mut d = Decoder::default();
        let mut enc = vec![0; 8]; // the decoder needs bytes before the section
        let mut buf = vec![0; syms.len()];
        // Twice, so the second section can repeat the code.
        for _ in 0..2 {
            let start = enc.len();
            e.encode(&mut enc, syms, 9);
            let mut at = start;
            buf.fill(0);
            d.decode(&mut buf, syms.len(), &enc, &mut at)
                .expect("decode");
            assert_eq!(at, enc.len());
            assert_eq!(buf, syms);
        }
        enc.len() / 2
    }

    #[test]
    fn only_random_bytes_look_random() {
        let mut r = Rng::new(3);
        for _ in 0..50 {
            let n = 16_384 + r.below(100_000) as usize;
            let mut syms: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
            assert!(looks_random(&syms));
            // One uneven bit, worth 1/64 of the size.
            for s in &mut syms {
                *s = *s & 127 | ((r.below(1000) < 295) as u8) << 7;
            }
            assert!(!looks_random(&syms));
        }
        assert!(!looks_random(&[]));
        assert!(!looks_random(&[7; 100_000]));
    }

    #[test]
    fn round_trips() {
        let mut r = Rng::new(1);
        for n in [
            0usize, 1, 2, 31, 32, 33, 63, 100, 1000, 1023, 1024, 1025, 4096, 100_000,
        ] {
            for alpha in [1u32, 2, 3, 16, 64, 256] {
                for shape in [4.0, 40.0] {
                    let syms: Vec<u8> = (0..n)
                        .map(|_| (r.exp() * alpha as f64 / shape).min(alpha as f64 - 1.0) as u8)
                        .collect();
                    round_trip(&syms);
                }
            }
        }
    }

    #[test]
    fn deep_trees_are_limited() {
        // Fibonacci counts force a very deep tree before limiting.
        let mut syms = Vec::new();
        let (mut a, mut b) = (1u32, 1u32);
        for s in 0..24u8 {
            syms.extend(std::iter::repeat_n(s, a as usize));
            (a, b) = (b, a + b);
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
        let mut d = Decoder::default();
        let mut buf = vec![0; 4000];
        for n in [130usize, 3000] {
            let mut e = Encoder::default();
            let mut seed = vec![0; 8];
            let syms: Vec<u8> = (0..n).map(|_| (r.exp() * 6.0).min(200.0) as u8).collect();
            e.encode(&mut seed, &syms, 9);
            for _ in 0..100_000 {
                let mut src = seed.clone();
                for _ in 0..1 + r.below(4) {
                    let at = 8 + r.below(src.len() as u32 - 8) as usize;
                    src[at] = r.next() as u8;
                }
                if r.below(8) == 0 {
                    src.truncate(8 + r.below(src.len() as u32 - 8) as usize);
                }
                let _ = d.decode(&mut buf, n, &src, &mut 8);
            }
        }
    }
}
