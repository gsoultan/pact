//! Canonical Huffman coding for byte sections: literals, commands, lengths
//! and offset symbols.
//!
//! Codes are at most 11 bits. A section of 1024 symbols or more is cut into
//! eight streams and one of 128 or more into two, so the decoder always has
//! several symbols in flight. When the codes are short, the decoder resolves two
//! symbols with one lookup.
//!
//! Section layout:
//!
//! ```text
//! u8 mode: 0 raw, 1 one repeated byte, 2 huffman, 3 huffman with the lengths
//!          of the last mode 2 section of the same kind, 4 huffman with the
//!          fixed code of its kind (see `fixed`), 5 huffman with up to four
//!          codes, for 1024 symbols or more
//! mode 5:     u16: for each value of the top three bits of a byte, lowest
//!             first, which code the byte after such a byte has, 2 bits each
//! mode 2, 5:  code lengths (see `write_lengths`), once for each code
//! mode 2-5:   the lengths of the streams: with eight streams a u16 for each but
//!             the last and a u24 for all together, else a varint for each
//!             the streams
//! ```
//!
//! In mode 5 the first symbol of a stream has the code for one after a 0.
//!
//! Stream `j` of `s` holds symbols `j*q .. min((j+1)*q, n)`, `q = ceil(n/s)`.
//! Every stream is backward: the encoder writes the last symbol first and
//! ends with a 1 bit, and the decoder starts at that mark. A code is written
//! so that the decoder meets its most significant bit first.

use crate::fixed::Fixed;
use crate::learnt::{CLASS, CLASSES, FIRST_CLASS};
use crate::{Error, varint};
use std::hint::select_unpredictable;

pub(crate) const MODE_RAW: u8 = 0;
pub(crate) const MODE_RLE: u8 = 1;
const MODE_HUFF: u8 = 2;
pub(crate) const MODE_REPEAT: u8 = 3;
pub(crate) const MODE_FIXED: u8 = 4;
pub(crate) const MODE_AFTER: u8 = 5;
/// Only for the literals of blocks that follow each other: the codes that both
/// sides have learnt; see `learnt`.
pub(crate) const MODE_LEARNT: u8 = 3;

/// Longest code, in bits.
pub(crate) const MAX_LEN: u32 = 11;
pub(crate) const LUT_SIZE: usize = 1 << MAX_LEN;
const LUT_SHIFT: u32 = 64 - MAX_LEN;
/// Sections shorter than this get no code of their own, and those shorter than
/// `MIN_FIXED` none at all.
const MIN_HUFF: usize = 32;
const MIN_FIXED: usize = 8;
/// Sections shorter than this try no code but the fixed one. A new one takes ten
/// bytes or more.
const ONLY_FIXED: usize = 64;
/// Sections from this size on may be judged by a sample.
const SAMPLE_FROM: usize = 1 << 12;
/// What a new code must save where speed counts most, in bytes. Reading a code
/// takes the decoder as long as writing a few KiB of output.
const QUICK_GAIN: usize = 32;
/// Sections from this size on use eight streams.
pub(crate) const MANY_FROM: usize = 1024;
const MANY: usize = 8;
/// Sections from this size on use two streams.
const FEW_FROM: usize = 128;
const FEW: usize = 2;
/// Lookups of one stream between refills: 5 * 11 bits fit in 56.
const PER_REFILL: usize = 5;
/// The most codes of a mode 5 section, and how many kinds of bytes before a
/// symbol choose among them: bytes are of one kind if [`KIND`] shifts them to
/// the same.
const CODES: usize = 4;
const KINDS: usize = 8;
const KIND: u32 = 5;
const _: () = assert!(CLASSES == CODES);
/// The largest section, which bounds a stream length to 16 bits.
pub(crate) const MAX_SECTION: usize = 1 << 18;

/// Code lengths for `counts`, none above `MAX`. Returns the total size of the
/// coded symbols in bits. At least two symbols must be present.
pub(crate) fn code_lengths<const N: usize, const MAX: usize>(
    counts: &[u32; N],
    lens: &mut [u8; N],
) -> u64 {
    const { assert!(N <= 256 && N <= 1 << MAX && MAX < 16) };
    // Present symbols sorted by count, as count << 8 | symbol, and two that
    // weigh more than any other node.
    let mut leaf = [0u32; 256 + 2];
    let mut n = 0;
    for (s, &c) in counts.iter().enumerate() {
        leaf[n] = c << 8 | s as u32;
        n += (c > 0) as usize;
    }
    leaf[..n].sort_unstable();
    let per_len = lengths_for::<MAX>(&mut leaf, n, 0);
    // The rarest symbols get the longest codes.
    lens.fill(0);
    let mut bits = 0;
    let mut rest = &leaf[..n];
    for l in (1..=MAX).rev() {
        let these;
        (these, rest) = rest.split_at(per_len[l] as usize);
        for &x in these {
            lens[(x & 255) as usize] = l as u8;
            bits += (x >> 8) * l as u32;
        }
    }
    bits as u64
}

/// A code with all symbols in the order of their counts, and then of their
/// numbers.
pub(crate) struct Sorted {
    syms: [u8; 256],
    /// How many have each length. The first have the longest.
    per_len: [u32; 16],
}

impl Sorted {
    /// The code for these counts, which are all above 0. Most are 1, and only one
    /// may be above 2^16.
    #[inline(always)]
    pub(crate) fn new(counts: &[u32; 256]) -> Self {
        let mut leaf = [0u32; 256 + 2];
        let mut more = [0u32; 256];
        let (mut ones, mut n) = (0, 0);
        for (s, &c) in counts.iter().enumerate() {
            let x = c << 8 | s as u32;
            leaf[ones] = x;
            more[n] = x;
            ones += (c == 1) as usize;
            n += (c != 1) as usize;
        }
        // They are in the order of symbols. Two rounds put them in that of counts,
        // without a branch that is hard to predict.
        let key = |x: u32, round: u32| (x >> 8).min(0xFFFF) as usize >> (8 * round) & 255;
        let mut from = [[0u8; 256]; 2];
        for &x in &more[..n] {
            for (round, from) in from.iter_mut().enumerate() {
                // At most 256 are the same, and then it does not matter.
                from[key(x, round as u32)] = from[key(x, round as u32)].wrapping_add(1);
            }
        }
        for from in &mut from {
            let mut at = 0u8;
            for f in from {
                at = at.wrapping_add(std::mem::replace(f, at));
            }
        }
        let mut once = [0u32; 256];
        for &x in &more[..n] {
            let to = &mut from[0][key(x, 0)];
            once[*to as usize] = x;
            *to = to.wrapping_add(1);
        }
        for &x in &once[..n] {
            let to = &mut from[1][key(x, 1)];
            leaf[ones + *to as usize] = x;
            *to = to.wrapping_add(1);
        }
        let per_len = lengths_for::<{ MAX_LEN as usize }>(&mut leaf, 256, ones / 2);
        Sorted {
            syms: std::array::from_fn(|i| leaf[i] as u8),
            per_len,
        }
    }

    /// The code that [`canonical`] makes for these lengths, none of which is 0.
    pub(crate) fn from_lengths(lens: &[u8; 256]) -> Self {
        let mut c = Sorted {
            syms: [0; 256],
            per_len: [0; 16],
        };
        let mut n = 0;
        for l in (1..=MAX_LEN as u8).rev() {
            for s in (0..256).filter(|&s| lens[s] == l) {
                c.syms[n] = s as u8;
                n += 1;
            }
            c.per_len[l as usize] = lens.iter().filter(|&&x| x == l).count() as u32;
        }
        c
    }

    /// The code in the top bits for each symbol, with its length in the low byte.
    pub(crate) fn codes(&self, codes: &mut [u64; 256]) {
        let (mut at, mut syms) = (0u64, &self.syms[..]);
        for l in (1..=MAX_LEN as usize).rev() {
            let these;
            (these, syms) = syms.split_at(self.per_len[l] as usize);
            for &s in these {
                codes[s as usize] = at | l as u64;
                at = at.wrapping_add(1 << (64 - l));
            }
        }
    }

    /// The table for it; see [`Lengths::fill`].
    #[inline(always)]
    pub(crate) fn fill(&self, table: &mut [u16; LUT_SIZE], mark: impl Fn(usize) -> u16) {
        let (mut rest, mut from) = (&mut table[..], &self.syms[..]);
        let mut entries = [0; 256];
        for l in (1..=MAX_LEN as usize).rev() {
            let these;
            (these, from) = from.split_at(self.per_len[l] as usize);
            let entries = &mut entries[..these.len()];
            for (e, &s) in entries.iter_mut().zip(these) {
                *e = (s as u16) << 8 | mark(s as usize) | l as u16;
            }
            rest = put_all(rest, entries, l);
        }
    }
}

/// How many of the `n` symbols in `leaf`, as `count << 8 | symbol` in order, get a
/// code of each length. The first get the longest ones. `twos` is how many pairs of
/// symbols at the front have a count of 1, as far as that is known.
#[inline(always)]
fn lengths_for<const MAX: usize>(leaf: &mut [u32; 256 + 2], n: usize, twos: usize) -> [u32; 16] {
    leaf[n..n + 2].fill(u32::MAX);

    // The two lightest nodes get a parent until there is only one. They are
    // at the front of one of two queues: leaves are sorted, and inner nodes
    // come out in order of weight. Which queue it is cannot be predicted, so
    // there is no branch on it.
    let mut inner = [u32::MAX; 256 + 1];
    // How many inner nodes had parents before each one was made.
    let mut before = [0u8; 256];
    // Nothing is lighter than two symbols with counts of 1.
    inner[..twos].fill(2);
    let (mut li, mut ii) = (2 * twos, 0);
    for next in twos..n - 1 {
        let (l0, l1) = (leaf[li] >> 8, leaf[li + 1] >> 8);
        let (i0, i1) = (inner[ii], inner[ii + 1]);
        let two_leaves = l1 <= i0;
        let two_inner = i1 < l0;
        let a = select_unpredictable(two_inner, i1, l0);
        let b = select_unpredictable(two_leaves, l1, i0);
        inner[next] = a.wrapping_add(b);
        before[next] = ii as u8;
        li = li + 1 + two_leaves as usize - two_inner as usize;
        ii = ii + 1 + two_inner as usize - two_leaves as usize;
    }

    // From the root down, the inner nodes of a level are the ones that have
    // their parent in the last level. All other children there are leaves.
    let mut per_len = [0u32; 16];
    let (mut first, mut nodes, mut len) = (n - 2, 1, 0);
    while nodes > 0 {
        let below = first - before[first] as usize;
        // Codes that are too long are cut.
        len = MAX.min(len + 1);
        per_len[len] += 2 * nodes - below as u32;
        first -= below;
        nodes = below as u32;
    }
    // Then the cheapest shorter codes get longer until the code is complete
    // again.
    let room = (1..=MAX).map(|l| (per_len[l] << (MAX - l)) as i32);
    let mut over = room.sum::<i32>() - (1 << MAX);
    while over > 0 {
        // Take one code of the longest length below the limit and split it,
        // or all that are needed if they get to the limit.
        let l = (1..MAX).rev().find(|&l| per_len[l] > 0).unwrap();
        let k = if l == MAX - 1 {
            per_len[l].min(over as u32)
        } else {
            1
        };
        per_len[l] -= k;
        per_len[l + 1] += k;
        over -= (k << (MAX - l - 1)) as i32;
    }
    while over < 0 {
        // The last split freed too much: shorten a code that fits the gap.
        let l = (2..=MAX)
            .find(|&l| per_len[l] > 0 && (1 << (MAX - l)) <= -over)
            .unwrap();
        per_len[l] -= 1;
        per_len[l - 1] += 1;
        over += 1 << (MAX - l);
    }
    per_len
}

/// How many streams a section of `n` symbols has.
fn streams(n: usize) -> usize {
    match n {
        MANY_FROM.. => MANY,
        FEW_FROM.. => FEW,
        _ => 1,
    }
}

/// The codes for `lens`, as `canonical` orders them: each in the top bits,
/// with its length in the low byte. Absent symbols get 0.
pub(crate) fn assign<const N: usize>(lens: &[u8; N], codes: &mut [u64; N]) {
    const { assert!(N.is_multiple_of(4)) };
    // A code follows from the last one of its length. Going through four
    // parts at once, that one is ready in time.
    let part = N / 4;
    let mut next = [[0u64; 16]; 4];
    for i in 0..part {
        for (k, next) in next.iter_mut().enumerate() {
            next[lens[k * part + i] as usize & 15] += 1;
        }
    }
    // Counts become the first code of each length in each part.
    let mut at = 0u64;
    for l in (1..16).rev() {
        for next in &mut next {
            let n = std::mem::replace(&mut next[l], at | l as u64);
            at = at.wrapping_add(n << (64 - l));
        }
    }
    let steps: [u64; 16] = std::array::from_fn(|l| ((l > 0) as u64).rotate_right(l as u32));
    for next in &mut next {
        next[0] = 0;
    }
    for i in 0..part {
        for (k, next) in next.iter_mut().enumerate() {
            let l = lens[k * part + i] as usize & 15;
            codes[k * part + i] = next[l];
            next[l] = next[l].wrapping_add(steps[l]);
        }
    }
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
/// Returns the bytes and how many count.
fn write_lengths(lens: &[u8; 256]) -> ([u8; 258], usize) {
    let max = lens.iter().rposition(|&l| l > 0).unwrap();
    // Gather symbols first, with extra bits above the low four. Whether a run
    // ends is hard to predict, so runs and lengths are written always and
    // kept only if they are there.
    let mut syms = [0u16; 256 + 4];
    let mut n = 0;
    let mut run = 0;
    for &l in &lens[..=max] {
        syms[n] = RUNS[run];
        n += (run > 0 && l > 0) as usize;
        syms[n] = l as u16;
        n += (l > 0) as usize;
        run = select_unpredictable(l > 0, 0, run + 1);
        if run == RUNS.len() - 1 {
            syms[n] = RUNS[run];
            n += 1;
            run = 0;
        }
    }
    let syms = &syms[..n];
    let mut counts = [[0u32; 16]; 4];
    let (fours, tail) = syms.as_chunks::<4>();
    for four in fours {
        for (c, &v) in counts.iter_mut().zip(four) {
            c[v as usize & 15] += 1;
        }
    }
    for &v in tail {
        counts[0][v as usize & 15] += 1;
    }
    let mut counts: [u32; 16] = std::array::from_fn(|s| counts.iter().map(|c| c[s]).sum());
    // A lone symbol still needs a partner for a complete code.
    let first = syms[0] as usize & 15;
    if counts[first] as usize == n {
        counts[(first + 1) % PRE_SYMS] = 1;
    }
    let mut pre = [0u8; 16];
    code_lengths::<16, { PRE_MAX as usize }>(&counts, &mut pre);
    let mut codes = [0u64; 16];
    assign(&pre, &mut codes);
    // The code, its length above bit 8, and with extra bits above bit 16.
    let codes: [u32; 16] = std::array::from_fn(|s| {
        let l = pre[s] as u32;
        let extra = match s {
            RUN_SHORT => 3,
            RUN_LONG => 7,
            _ => 0,
        };
        (codes[s] & !63).reverse_bits() as u32 | l << 8 | (l + extra) << 16
    });
    // At most 42 bits and then 7 a symbol, or 14 for a run, which stands for
    // two symbols or more.
    let mut out = [0u8; 258];
    let (mut acc, mut bits, mut at) = (0u64, 0, 2);
    for &l in &pre[..PRE_SYMS] {
        acc |= (l as u64) << bits;
        bits += 3;
    }
    for four in syms.chunks(4) {
        out[at..at + 8].copy_from_slice(&acc.to_le_bytes());
        at += bits as usize >> 3;
        acc >>= bits & !7;
        bits &= 7;
        for &v in four {
            let c = codes[v as usize & 15];
            acc |= ((c & 255 | (v as u32 >> 4) << (c >> 8 & 15)) as u64) << bits;
            bits += c >> 16;
        }
    }
    out[at..at + 8].copy_from_slice(&acc.to_le_bytes());
    at += bits.div_ceil(8) as usize;
    (out[0], out[1]) = (max as u8, (at - 2) as u8);
    (out, at)
}

/// The symbol for a run of absent symbols, by its length.
static RUNS: [u16; 138] = {
    let mut t = [0; 138];
    let mut n = 2;
    while n < 138 {
        t[n] = if n < 10 {
            RUN_SHORT | (n - 2) << 4
        } else {
            RUN_LONG | (n - 10) << 4
        } as u16;
        n += 1;
    }
    t
};

/// The symbols of a code, each with its length.
struct Lengths {
    /// The symbols there are, lowest first, with their lengths above bit 8.
    syms: [u16; 256],
    n: usize,
    /// How many have each length.
    counts: [u32; 16],
}

/// What a symbol of the small code stands for: in the low byte the length of
/// its code and extra bits, above bit 8 the length of its code alone, above
/// bit 12 the code length it says, or 0 for a run; above bit 16 how many
/// symbols it covers without the extra bits; above bit 24 a mask for those.
static MEANINGS: [u32; PRE_SYMS] = {
    let mut t = [0; PRE_SYMS];
    let mut v = 0;
    while v < PRE_SYMS {
        let (extra, covers) = match v {
            RUN_SHORT => (3, 2),
            RUN_LONG => (7, 10),
            _ => (0, 1),
        };
        let says = if extra > 0 { 0 } else { v as u32 };
        t[v] = extra | says << 12 | covers << 16 | ((1 << extra) - 1) << 24;
        v += 1;
    }
    t
};

/// Reads what [`write_lengths`] wrote. Returns the bytes used. The lengths
/// are checked to form a complete code.
#[inline(always)]
fn read_lengths(src: &[u8]) -> Result<(usize, Lengths), Error> {
    let (&[max, len], rest) = src.split_first_chunk::<2>().ok_or(Error::Corrupt)?;
    let (max, len) = (max as usize, len as usize);
    let body = rest.get(..len).ok_or(Error::Corrupt)?;
    // A zero-padded copy keeps every load in bounds.
    let mut buf = [0u8; 256 + 8];
    match rest.first_chunk::<256>() {
        Some(all) => buf[..256].copy_from_slice(all),
        None => buf[..len].copy_from_slice(body),
    }
    let mut pre = [0u8; PRE_SYMS];
    let head = u64::from_le_bytes(*buf.first_chunk().unwrap());
    for (k, l) in pre.iter_mut().enumerate() {
        *l = (head >> (3 * k) & 7) as u8;
    }
    if kraft(&pre, PRE_MAX) != 1 << PRE_MAX {
        return Err(Error::Corrupt);
    }
    let mut lut = [0u32; 1 << PRE_MAX];
    canonical(&pre, PRE_MAX, |s, l, c| {
        let first = (c.reverse_bits() >> (32 - l)) as usize;
        for e in lut[first..].iter_mut().step_by(1 << l) {
            *e = MEANINGS[s] + (l | l << 8);
        }
    });
    let mut all = Lengths {
        syms: [0; 256],
        n: 0,
        counts: [0; 16],
    };
    let mut bit = 3 * PRE_SYMS;
    let mut s = 0;
    // Whether a symbol is a length or a run is hard to predict, so there is no
    // branch on it: a length is put down always and kept only if it is one.
    while s <= max {
        let at = (bit >> 3).min(256);
        let mut w = u64::from_le_bytes(*buf[at..].first_chunk().unwrap()) >> (bit & 7);
        // Four take up to 56 bits.
        for _ in 0..4 {
            let e = lut[w as usize & 127];
            let says = e >> 12 & 15;
            all.syms[all.n] = (s as u32 | says << 8) as u16;
            all.counts[says as usize] += 1;
            all.n += (says > 0) as usize;
            s += (e >> 16 & 255) as usize + ((w >> (e >> 8 & 15)) as u32 & e >> 24) as usize;
            w >>= e & 15;
            bit += (e & 15) as usize;
            if s > max {
                break;
            }
        }
    }
    all.counts[0] = 0;
    let sum = (1..=MAX_LEN as usize).map(|l| all.counts[l] << (MAX_LEN as usize - l));
    if s != max + 1 || bit > len * 8 || sum.sum::<u32>() != LUT_SIZE as u32 {
        return Err(Error::Corrupt);
    }
    Ok((2 + len, all))
}

impl Lengths {
    /// Fills a table with the symbol that each [`MAX_LEN`] bits start with
    /// above bit 8, the length of its code, and what `mark` says for it.
    #[inline(always)]
    fn fill(&self, table: &mut [u16; LUT_SIZE], mark: impl Fn(usize) -> u16) {
        // Longer codes take the lower values, ties go by symbol.
        let mut next = [0u32; 16];
        let mut at = 0;
        for l in (1..=MAX_LEN as usize).rev() {
            next[l] = at;
            at += self.counts[l];
        }
        let mut order = [0u16; 256];
        for &x in &self.syms[..self.n] {
            let (s, l) = (x as usize & 255, x as usize >> 8 & 15);
            order[next[l] as usize & 255] = (s << 8) as u16 | mark(s) | l as u16;
            next[l] += 1;
        }
        let mut rest = &mut table[..];
        let mut from = &order[..];
        for l in (1..=MAX_LEN as usize).rev() {
            let these;
            (these, from) = from.split_at(self.counts[l] as usize);
            rest = put_all(rest, these, l);
        }
    }
}

/// Each of `from`, which have codes of length `l`, takes the next places of a table
/// that start with one. Returns what is left of it.
#[inline(always)]
fn put_all<'a>(rest: &'a mut [u16], these: &[u16], l: usize) -> &'a mut [u16] {
    #[inline(always)]
    fn put<'a, const RUN: usize>(table: &'a mut [u16], from: &[u16]) -> &'a mut [u16] {
        let (these, rest) = table.split_at_mut(RUN * from.len());
        for (to, &e) in these.as_chunks_mut::<RUN>().0.iter_mut().zip(from) {
            *to = [e; RUN];
        }
        rest
    }
    match l {
        11 => put::<1>(rest, these),
        10 => put::<2>(rest, these),
        9 => put::<4>(rest, these),
        8 => put::<8>(rest, these),
        7 => put::<16>(rest, these),
        6 => put::<32>(rest, these),
        5 => put::<64>(rest, these),
        4 => put::<128>(rest, these),
        3 => put::<256>(rest, these),
        2 => put::<512>(rest, these),
        _ => put::<1024>(rest, these),
    }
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

/// How far apart the groups of eight bytes are that `sample` counts in a section
/// of `n`. The distance changes all the time, or a table with rows of that
/// length would show the same few columns every time.
#[inline(always)]
fn sample_steps(n: usize) -> &'static [usize; 8] {
    match n {
        0..8192 => &[11, 25, 17, 29, 13, 21, 19, 23],
        8192..32768 => &[23, 41, 27, 37, 25, 43, 29, 29],
        _ => &[47, 79, 59, 71, 53, 73, 61, 71],
    }
}

/// Counts some of the bytes, spread evenly, and gives each other byte that
/// occurs a count of one. With `V3`, for CPUs with AVX2.
///
/// # Safety
/// The CPU must have what `V3` says.
#[inline(always)]
unsafe fn sample<const V3: bool>(syms: &[u8], counts: &mut [u32; 256]) {
    let steps = sample_steps(syms.len());
    let mut t = [[0u32; 256]; 4];
    let (mut rest, mut k) = (syms, 0);
    while let Some(part) = rest.first_chunk::<8>() {
        let w = u64::from_le_bytes(*part);
        for i in 0..8 {
            t[i & 3][(w >> (8 * i)) as usize & 255] += 1;
        }
        rest = rest.get(steps[k % 8]..).unwrap_or(&[]);
        k += 1;
    }
    for (s, c) in counts.iter_mut().enumerate() {
        *c = t[0][s] + t[1][s] + t[2][s] + t[3][s];
    }
    #[cfg(target_arch = "x86_64")]
    if V3 {
        // SAFETY: as the caller promises.
        return unsafe { count_missed_avx2(syms, counts) };
    }
    count_missed(syms, counts);
}

/// Gives every byte that is in `syms` but has no count a count of one.
fn count_missed(syms: &[u8], counts: &mut [u32; 256]) {
    let mut there = [0u32; 256];
    for &s in syms {
        there[s as usize] = 1;
    }
    for (c, there) in counts.iter_mut().zip(there) {
        *c = there.max(*c);
    }
}

/// The same for CPUs with AVX2, which can check 32 bytes at once.
///
/// # Safety
/// The CPU must have AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn count_missed_avx2(syms: &[u8], counts: &mut [u32; 256]) {
    use std::arch::x86_64::*;
    // For each low half of a byte, the high halves that it has a count with,
    // as a set of bits: first those below 8, then the others.
    let mut have = [[0u8; 16]; 2];
    for (s, &c) in counts.iter().enumerate() {
        have[s >> 7][s & 15] |= ((c > 0) as u8) << (s >> 4 & 7);
    }
    let bits = _mm256_set1_epi64x(0x8040_2010_0804_0201_u64 as i64);
    let (low, top) = (_mm256_set1_epi8(15), _mm256_set1_epi8(-128));
    // Not zero where a byte has no count.
    let missed = |have: &[[u8; 16]; 2], v: __m256i| {
        // SAFETY: each array has as many bytes as is loaded from it.
        let table = have
            .each_ref()
            .map(|t| unsafe { _mm_loadu_si128(t.as_ptr().cast()) });
        let [below, above] = table.map(|t| _mm256_broadcastsi128_si256(t));
        // A shuffle gives 0 where the top bit of the index is set.
        let sets = _mm256_or_si256(
            _mm256_shuffle_epi8(below, v),
            _mm256_shuffle_epi8(above, _mm256_xor_si256(v, top)),
        );
        let high = _mm256_and_si256(_mm256_srli_epi16::<4>(v), low);
        _mm256_andnot_si256(sets, _mm256_shuffle_epi8(bits, high))
    };
    // SAFETY: an array of 32 bytes is as long as a vector.
    let load = |part: &[u8; 32]| unsafe { _mm256_loadu_si256(part.as_ptr().cast()) };
    let (blocks, tail) = syms.as_chunks::<256>();
    for block in blocks {
        let parts = block.as_chunks::<32>().0;
        let mut any = _mm256_setzero_si256();
        for part in parts {
            any = _mm256_or_si256(any, missed(&have, load(part)));
        }
        if _mm256_testz_si256(any, any) != 0 {
            continue;
        }
        for part in parts {
            let none = _mm256_cmpeq_epi8(missed(&have, load(part)), _mm256_setzero_si256());
            let mut at = !_mm256_movemask_epi8(none) as u32;
            while at > 0 {
                let s = part[at.trailing_zeros() as usize] as usize;
                counts[s] = 1;
                have[s >> 7][s & 15] |= 1 << (s >> 4 & 7);
                at &= at - 1;
            }
        }
    }
    for &s in tail {
        counts[s as usize] = counts[s as usize].max(1);
    }
}

/// The least bits that `n` symbols with these counts, less than [`SAMPLE_FROM`],
/// can take by their entropy.
fn least_bits(counts: &[u32; 256], n: usize) -> u64 {
    /// `c * log2(c)` in 1/16, rounded down for the whole and up for a part.
    static TERMS: [u32; SAMPLE_FROM] = {
        let mut t = [0; SAMPLE_FROM];
        let mut c = 1;
        while c < SAMPLE_FROM {
            let whole = c.ilog2();
            // The fraction's bits: squaring doubles the logarithm.
            let mut x = (c as u64) << (30 - whole);
            let mut log = whole as u64;
            let mut k = 0;
            while k < 12 {
                x = (x * x) >> 30;
                log = log << 1 | x >> 31;
                if x >= 1 << 31 {
                    x >>= 1;
                }
                k += 1;
            }
            t[c] = ((c as u64 * log) >> 8) as u32;
            c += 1;
        }
        t
    };
    let terms = |c: usize| TERMS[c & (SAMPLE_FROM - 1)];
    let sum: u32 = counts.iter().map(|&c| terms(c as usize)).sum();
    (terms(n).saturating_sub(sum) / 16) as u64
}

/// About how many bits `syms` take when coded, by their entropy.
pub(crate) fn estimate(syms: &[u8]) -> u64 {
    let mut counts = [0; 256];
    histogram(syms, &mut counts);
    if syms.len() < SAMPLE_FROM {
        return least_bits(&counts, syms.len());
    }
    let sum: f32 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| c as f32 * (c as f32).log2())
        .sum();
    let n = syms.len().max(1) as f32;
    (n * n.log2() - sum) as u64
}

/// About how many bits symbols with these counts take as a section.
pub(crate) fn cost(counts: &[u32; 256]) -> u64 {
    let n = counts.iter().map(|&c| c as u64).sum::<u64>();
    if counts.iter().filter(|&&c| c > 0).count() < 2 {
        return 16;
    }
    // A new code takes about 60 bytes.
    let bits = code_lengths::<256, { MAX_LEN as usize }>(counts, &mut [0; 256]);
    (bits + 60 * 8).min(n * 8 + 8)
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
#[cfg(test)]
pub(crate) fn raw(dst: &mut Vec<u8>, syms: &[u8]) {
    dst.push(MODE_RAW);
    dst.extend_from_slice(syms);
}

/// More than the room that writing a section of `n` symbols can take, which is
/// more than what it takes in the end: 11 bits a symbol and a few words for
/// streams, and up to 257 bytes before those.
pub(crate) fn section_room(n: usize) -> usize {
    n * MAX_LEN as usize / 8 + 450
}

/// The same for a section with up to [`CODES`] codes.
pub(crate) fn section_room_after(n: usize) -> usize {
    section_room(n) + 257 * (CODES - 1)
}

/// Encodes the sections of one kind. Keep one per kind.
#[derive(Clone)]
pub(crate) struct Encoder {
    counts: [u32; 256],
    lens: [u8; 256],
    /// The lengths last written, for [`MODE_REPEAT`].
    last: [u8; 256],
    has_last: bool,
    /// The code in the top bits, its length in the low byte.
    codes: [u64; 256],
    /// The code for short sections, if this kind has one.
    fixed: Option<&'static Fixed>,
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder {
            fixed: None,
            counts: [0; 256],
            lens: [0; 256],
            last: [0; 256],
            has_last: false,
            codes: [0; 256],
        }
    }
}

impl Encoder {
    /// For a kind that has a fixed code.
    pub(crate) fn with_fixed(fixed: &'static Fixed) -> Self {
        Encoder {
            fixed: Some(fixed),
            ..Self::default()
        }
    }

    /// Changes the fixed code.
    pub(crate) fn use_fixed(&mut self, fixed: &'static Fixed) {
        self.fixed = Some(fixed);
    }

    /// Forgets the last code. Call at the start of each block.
    pub(crate) fn reset(&mut self) {
        self.has_last = false;
    }

    /// Whether a section can repeat an earlier code.
    pub(crate) fn can_repeat(&self) -> bool {
        self.has_last
    }

    /// Appends a section for `syms`. It is stored raw unless coding saves
    /// more than `len >> min_gain` bytes. With `quick`, a new code must also
    /// save [`QUICK_GAIN`] bytes, and that of a long section fits only a sample
    /// of it. With `V3`, for CPUs with AVX2.
    ///
    /// # Safety
    /// The CPU must have what `V3` says.
    #[inline(always)]
    pub(crate) unsafe fn encode<const V3: bool>(
        &mut self,
        dst: &mut Vec<u8>,
        syms: &[u8],
        min_gain: u32,
        quick: bool,
    ) {
        let at = dst.len();
        dst.push(MODE_RAW);
        dst.reserve(section_room(syms.len()));
        // SAFETY: as the caller promises.
        let mode = unsafe { self.encode_body::<V3>(dst, syms, min_gain, quick, usize::MAX) };
        dst[at] = mode.expect("there is no limit");
    }

    /// Like [`encode`](Self::encode), but the mode is returned and not written,
    /// or None if `dst` would not stay shorter than `end`. This never asks for
    /// more room than that. Some of the section may be in `dst` then. It is
    /// faster with [`section_room`] bytes of spare capacity.
    ///
    /// # Safety
    /// The CPU must have what `V3` says.
    #[inline(always)]
    pub(crate) unsafe fn encode_body<const V3: bool>(
        &mut self,
        dst: &mut Vec<u8>,
        syms: &[u8],
        min_gain: u32,
        quick: bool,
        end: usize,
    ) -> Option<u8> {
        let n = syms.len();
        debug_assert!(n <= MAX_SECTION);
        let start = dst.len();
        let put = |dst: &mut Vec<u8>, b: &[u8]| {
            let fits = dst.len() + b.len() < end;
            if fits {
                dst.extend_from_slice(b);
            }
            fits
        };
        let raw = |dst: &mut Vec<u8>| {
            dst.truncate(start);
            put(dst, syms).then_some(MODE_RAW)
        };
        let tight = dst.capacity() - start < section_room(n);
        if n < ONLY_FIXED {
            if n > 1 && syms.iter().all(|&s| s == syms[0]) {
                return put(dst, &syms[..1]).then_some(MODE_RLE);
            }
            return match self.fixed {
                Some(f) if n >= MIN_FIXED => {
                    let bits: usize = syms.iter().map(|&s| f.lens[s as usize] as usize).sum();
                    // An end mark and a length take a byte each.
                    if bits / 8 + 2 >= n {
                        return raw(dst);
                    }
                    if tight {
                        return write_tight(One(&f.codes), dst, syms, 1, end).then_some(MODE_FIXED);
                    }
                    write_streams::<1>(One(&f.codes), dst, syms);
                    (dst.len() < end).then_some(MODE_FIXED)
                }
                _ => raw(dst),
            };
        }
        let mut counted = n as u64;
        if quick && n >= SAMPLE_FROM {
            // SAFETY: as the caller promises.
            unsafe { sample::<V3>(syms, &mut self.counts) };
            counted = self.counts.iter().sum::<u32>() as u64;
        } else {
            histogram(syms, &mut self.counts);
        }
        if self.counts[syms[0] as usize] as u64 == counted {
            return put(dst, &syms[..1]).then_some(MODE_RLE);
        }
        let streams = streams(n);
        // Sizes and end marks.
        let fixed = if streams == MANY { 28 } else { 3 * streams };
        // What all symbols take, going by those that were counted.
        let size = |bits: u64| (bits * n as u64 / counted) as usize / 8 + fixed;
        let most = n - (n >> min_gain);
        // The fixed code takes no time to read.
        let fixed_size = match self.fixed {
            Some(f) if n < SAMPLE_FROM => {
                let sum = self.counts.iter().zip(&f.lens);
                size(sum.map(|(&c, &l)| c * l as u32).sum::<u32>() as u64)
            }
            _ => usize::MAX,
        };
        // Making a code takes time, too, and is not needed to see that it would
        // not do. The lengths take a byte for two symbols or so, and more than this.
        let kinds = self.counts.iter().map(|&c| (c > 0) as u64);
        let hopeless = !self.has_last
            && fixed_size < most
            && fixed_size
                <= size(least_bits(&self.counts, n) + 64 + 2 * kinds.sum::<u64>())
                    + if quick { QUICK_GAIN } else { 0 };
        let bits = match hopeless {
            true => u32::MAX as u64,
            false => code_lengths::<256, { MAX_LEN as usize }>(&self.counts, &mut self.lens),
        };
        // Would the last code do as well as a new one and its lengths?
        let mut repeat = false;
        if self.has_last {
            let mut old = 0;
            let mut usable = true;
            for (&c, &l) in self.counts.iter().zip(&self.last) {
                usable &= c == 0 || l > 0;
                old += c * l as u32;
            }
            let old = size(old as u64);
            repeat = usable && old <= size(bits) + 40 && old < most;
        }
        let mut mode = MODE_REPEAT;
        let mut codes = &self.codes;
        if !repeat {
            let least = if quick { QUICK_GAIN } else { 0 };
            let mut new = size(bits);
            let (mut head, mut head_len) = ([0; 258], 0);
            if new < most.min(fixed_size) {
                (head, head_len) = write_lengths(&self.lens);
                new += head_len;
            }
            if fixed_size <= new + least {
                if fixed_size >= most {
                    return raw(dst);
                }
                mode = MODE_FIXED;
                codes = &self.fixed.unwrap().codes;
            } else {
                if new >= most || new + least >= n {
                    return raw(dst);
                }
                if !put(dst, &head[..head_len]) {
                    return None;
                }
                mode = MODE_HUFF;
                self.last = self.lens;
                self.has_last = true;
                assign(&self.lens, &mut self.codes);
                codes = &self.codes;
            }
        }
        let code = One(codes);
        if tight {
            let before = dst.len();
            let size = tight_size(code, syms, streams);
            // A sample can be wrong.
            if before - start + size > n {
                self.has_last = false;
                return raw(dst);
            }
            return write_tight(code, dst, syms, streams, end).then_some(mode);
        }
        match streams {
            #[cfg(target_arch = "x86_64")]
            MANY if V3 && dst.capacity() - dst.len() >= eight_room(n) => {
                // SAFETY: the caller promises what the CPU has. The room was
                // just checked, and there are enough symbols.
                unsafe { write_eight(code, dst, syms) }
            }
            MANY => write_streams::<MANY>(code, dst, syms),
            FEW => write_streams::<FEW>(code, dst, syms),
            _ => write_streams::<1>(code, dst, syms),
        }
        // A sample can be wrong.
        if dst.len() - start > n {
            self.has_last = false;
            return raw(dst);
        }
        (dst.len() < end).then_some(mode)
    }
}

impl Encoder {
    /// Appends a section for literals that goes up to the end of what it is in, so
    /// that it says less: there is no mode, which is returned, and no length for
    /// the last of one or two streams. `learnt` are the codes for
    /// [`MODE_LEARNT`], by class. A new code must save `gain` bytes. With `V3`,
    /// for CPUs with AVX2.
    ///
    /// # Safety
    /// The CPU must have what `V3` says.
    #[inline(always)]
    pub(crate) unsafe fn encode_open<const V3: bool>(
        &mut self,
        dst: &mut Vec<u8>,
        syms: &[u8],
        learnt: Option<&[[u64; 256]; CODES]>,
        gain: usize,
    ) -> u8 {
        let n = syms.len();
        debug_assert!(n <= MAX_SECTION);
        if n > 1 && syms.iter().all(|&s| s == syms[0]) {
            dst.push(syms[0]);
            return MODE_RLE;
        }
        let streams = streams(n);
        // With sizes and end marks.
        let size = |bits: u64| {
            let more = match streams {
                MANY => 28,
                FEW => 3,
                _ => 1,
            };
            bits as usize / 8 + more
        };
        let (mut best, mut mode) = (n, MODE_RAW);
        if let Some(codes) = learnt {
            let code = ByClass(codes);
            let parts = syms.chunks(n.div_ceil(streams).max(1));
            let bits = parts.map(|part| code.bits(part)).sum();
            if size(bits) < n {
                (best, mode) = (size(bits), MODE_LEARNT);
            }
        }
        let mut head = ([0; 258], 0);
        if n >= ONLY_FIXED {
            histogram(syms, &mut self.counts);
            let least = match n {
                ..SAMPLE_FROM => least_bits(&self.counts, n),
                _ => 0,
            };
            let kinds = self.counts.iter().map(|&c| (c > 0) as u64).sum::<u64>();
            if size(least + 64 + 2 * kinds) + gain < best {
                let bits = code_lengths::<256, { MAX_LEN as usize }>(&self.counts, &mut self.lens);
                let new = write_lengths(&self.lens);
                if size(bits) + new.1 + gain < best {
                    (head, mode) = (new, MODE_HUFF);
                    assign(&self.lens, &mut self.codes);
                }
            }
        }
        match mode {
            MODE_RAW => dst.extend_from_slice(syms),
            MODE_HUFF => {
                dst.extend_from_slice(&head.0[..head.1]);
                // SAFETY: as the caller promises.
                unsafe { write_open::<V3>(One(&self.codes), dst, syms) };
            }
            // SAFETY: as the caller promises.
            _ => unsafe { write_open::<V3>(ByClass(learnt.unwrap()), dst, syms) },
        }
        mode
    }
}

/// Appends the streams for `syms`, without the length of the last if there are one
/// or two. With `V3`, for CPUs with AVX2.
///
/// # Safety
/// The CPU must have what `V3` says.
#[inline(always)]
unsafe fn write_open<const V3: bool>(code: impl Code, dst: &mut Vec<u8>, syms: &[u8]) {
    let n = syms.len();
    match streams(n) {
        #[cfg(target_arch = "x86_64")]
        MANY if V3 => {
            dst.reserve(eight_room(n));
            // SAFETY: the caller promises what the CPU has. There is room now,
            // and there are enough symbols.
            unsafe { write_eight(code, dst, syms) }
        }
        MANY => write_streams::<MANY>(code, dst, syms),
        FEW => {
            let at = dst.len();
            // The first has at most 512 symbols, or 704 bytes.
            dst.extend_from_slice(&[0; 2]);
            let (a, b) = syms.split_at(n.div_ceil(2));
            let mid = write_two(code, dst, [a, b]);
            let len = mid - at - 2;
            varint::set(dst, at, len as u64);
            if len < 0x80 {
                dst.copy_within(at + 2.., at + 1);
                dst.truncate(dst.len() - 1);
            }
        }
        _ => {
            let mid = write_two(code, dst, [syms, &[]]);
            // Drop the end mark of a stream of nothing.
            dst.truncate(mid);
        }
    }
}

/// Codes of symbols in a section, each in the top bits with its length in the
/// low byte.
trait Code: Copy {
    /// How many symbols at the start of a stream [`of`](Self::of) is not for.
    const FIRST: usize;

    /// Where the code is for the symbol at `s`.
    ///
    /// # Safety
    /// The symbol and [`FIRST`](Self::FIRST) before it must be readable.
    unsafe fn of(&self, s: *const u8) -> *const u64;

    /// The code for the symbol at the start of a stream.
    fn first(&self, s: u8) -> u64;

    /// The code for symbol `i` of a stream, slowly.
    fn at(&self, stream: &[u8], i: usize) -> u64 {
        if i < Self::FIRST {
            return self.first(stream[i]);
        }
        // SAFETY: this points into the stream, with that many before it.
        unsafe { *self.of(&raw const stream[i - Self::FIRST..][Self::FIRST]) }
    }
}

/// One code for all.
#[derive(Clone, Copy)]
struct One<'a>(&'a [u64; 256]);

impl Code for One<'_> {
    const FIRST: usize = 0;

    #[inline(always)]
    unsafe fn of(&self, s: *const u8) -> *const u64 {
        // SAFETY: the caller vouches for the symbol.
        &self.0[unsafe { *s } as usize]
    }

    #[inline(always)]
    fn first(&self, s: u8) -> u64 {
        self.0[s as usize]
    }
}

/// The code for a symbol, by the kind of byte before it.
#[derive(Clone, Copy)]
struct After<'a>([&'a [u64; 256]; KINDS]);

impl Code for After<'_> {
    const FIRST: usize = 1;

    #[inline(always)]
    unsafe fn of(&self, s: *const u8) -> *const u64 {
        // SAFETY: the caller vouches for both symbols.
        let (last, s) = unsafe { (*s.sub(1), *s) };
        &self.0[(last >> KIND) as usize][s as usize]
    }

    #[inline(always)]
    fn first(&self, s: u8) -> u64 {
        self.0[0][s as usize]
    }
}

/// The code for a literal, by the class of the byte before it.
#[derive(Clone, Copy)]
struct ByClass<'a>(&'a [[u64; 256]; CODES]);

impl ByClass<'_> {
    /// How many bits a stream takes.
    #[inline(always)]
    fn bits(&self, stream: &[u8]) -> u64 {
        let (mut bits, mut class) = (0, FIRST_CLASS);
        for &s in stream {
            bits += self.0[class & (CODES - 1)][s as usize] & 63;
            class = CLASS[s as usize] as usize;
        }
        bits
    }
}

impl Code for ByClass<'_> {
    const FIRST: usize = 1;

    #[inline(always)]
    unsafe fn of(&self, s: *const u8) -> *const u64 {
        // SAFETY: the caller vouches for both symbols.
        let (last, s) = unsafe { (*s.sub(1), *s) };
        &self.0[CLASS[last as usize] as usize & (CODES - 1)][s as usize]
    }

    #[inline(always)]
    fn first(&self, s: u8) -> u64 {
        self.0[FIRST_CLASS][s as usize]
    }
}

/// The bytes that `syms` takes in so many streams, with their lengths.
#[cold]
#[inline(never)]
fn tight_size(code: impl Code, syms: &[u8], streams: usize) -> usize {
    let sizes = stream_sizes(code, syms, streams);
    let all = sizes.iter().sum::<usize>();
    all + match streams {
        MANY => 2 * (MANY - 1) + 3,
        s => sizes[..s].iter().map(|&l| varint::len(l as u64)).sum(),
    }
}

fn stream_sizes(code: impl Code, syms: &[u8], streams: usize) -> [usize; MANY] {
    let mut sizes = [0; MANY];
    let parts = syms.chunks(syms.len().div_ceil(streams));
    for (size, part) in sizes.iter_mut().zip(parts) {
        let bits: u64 = (0..part.len()).map(|i| code.at(part, i) & 63).sum();
        // And the mark at the end.
        *size = (bits as usize + 1).div_ceil(8);
    }
    sizes
}

/// Does what `write_streams` does, where there may be no more room than that
/// takes, but slowly. Writes nothing and returns false if `dst` would not stay
/// shorter than `end`.
#[cold]
#[inline(never)]
fn write_tight(
    code: impl Code,
    dst: &mut Vec<u8>,
    syms: &[u8],
    streams: usize,
    end: usize,
) -> bool {
    if dst.len() + tight_size(code, syms, streams) >= end {
        return false;
    }
    let sizes = stream_sizes(code, syms, streams);
    if streams == MANY {
        for &size in &sizes[..MANY - 1] {
            dst.extend_from_slice(&(size as u16).to_le_bytes());
        }
        let all = sizes.iter().sum::<usize>() as u32;
        dst.extend_from_slice(&all.to_le_bytes()[..3]);
    } else {
        for &size in &sizes[..streams] {
            varint::put(dst, size as u64);
        }
    }
    for part in syms.chunks(syms.len().div_ceil(streams)) {
        let (mut acc, mut n) = (0u64, 0);
        for i in (0..part.len()).rev() {
            let code = code.at(part, i);
            let len = code & 63;
            acc |= (code >> (64 - len)) << n;
            n += len;
            while n >= 8 {
                dst.push(acc as u8);
                acc >>= 8;
                n -= 8;
            }
        }
        dst.push(acc as u8 | 1 << n);
    }
    true
}

/// Appends the lengths of the streams for `syms` and the streams.
#[inline(always)]
fn write_streams<const S: usize>(code: impl Code, dst: &mut Vec<u8>, syms: &[u8]) {
    if S < MANY {
        return write_few::<S>(code, dst, syms);
    }
    let sizes = dst.len();
    dst.resize(sizes + 2 * (S - 1) + 3, 0);
    let first = dst.len();
    let q = syms.len().div_ceil(S);
    let part = |j: usize| &syms[(j * q).min(syms.len())..((j + 1) * q).min(syms.len())];
    for j in (0..S).step_by(2) {
        let at = dst.len();
        let mid = write_two(code, dst, [part(j), part(j + 1)]);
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

/// The same for one or two streams.
fn write_few<const S: usize>(code: impl Code, dst: &mut Vec<u8>, syms: &[u8]) {
    let sizes = dst.len();
    // A stream of so few symbols has under 16384 bytes.
    dst.resize(sizes + 2 * S, 0);
    let first = dst.len();
    let (a, b) = syms.split_at(syms.len().div_ceil(S));
    let mid = write_two(code, dst, [a, b]);
    if S == 1 {
        // Drop the end mark of a stream of nothing.
        dst.truncate(mid);
    }
    let mut at = sizes;
    for len in [mid - first, dst.len() - mid].into_iter().take(S) {
        at = varint::set(dst, at, len as u64);
    }
    if at < first {
        dst.copy_within(first.., at);
        dst.truncate(dst.len() - (first - at));
    }
}

/// Does what `write_streams` does for eight streams, by adding a symbol to
/// each of them at a time.
///
/// # Safety
/// The CPU must have AVX2, BMI1, BMI2 and LZCNT. There must be
/// [`MANY_FROM`] symbols or more, and `dst` must have room for
/// [`eight_room`] more bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
unsafe fn write_eight<C: Code>(from: C, dst: &mut Vec<u8>, syms: &[u8]) {
    use std::arch::x86_64::*;
    let n = syms.len();
    const { assert!(MANY == 8) };
    debug_assert!(n >= MANY_FROM && dst.capacity() - dst.len() >= eight_room(n));
    // The last stream is the shortest: it says how many groups all of them
    // have. The symbols before those are written last.
    let q = n.div_ceil(8);
    let part = |j: usize| &syms[j * q..((j + 1) * q).min(n)];
    // So are those whose code does not follow from the symbol before.
    let groups = (part(7).len() - C::FIRST) / PER_REFILL;
    let heads: [usize; 8] = std::array::from_fn(|j| part(j).len() - groups * PER_REFILL);
    let room = stream_room(q);
    let all = |x: i64| _mm256_set1_epi64x(x);
    // SAFETY: the symbols that are read lie between the end of a head and
    // the end of its part. Each stream is written to a room of its own in
    // the spare capacity, and stays in it for the reasons that `write_two`
    // gives. All bytes up to the new length are written.
    unsafe {
        let first = dst.as_mut_ptr().add(dst.len() + 17);
        let code = |j: usize, i: usize| {
            debug_assert!(j * q + heads[j] + i < n && heads[j] + i >= C::FIRST);
            from.of(syms.as_ptr().add(j * q + heads[j] + i))
                .cast::<f64>()
        };
        // Symbol `i` of the groups, from stream `j` and the next three.
        let four = |j: usize, i: usize| {
            let ab = _mm_loadh_pd(_mm_load_sd(code(j, i)), code(j + 1, i));
            let cd = _mm_loadh_pd(_mm_load_sd(code(j + 2, i)), code(j + 3, i));
            _mm256_castpd_si256(_mm256_set_m128d(cd, ab))
        };
        // Two halves of what `Bits` has, except that `n` is exact.
        let mut acc = [all(0); 2];
        let mut bits = [all(0); 2];
        let mut to = [0, 4].map(|j| {
            let to = |j: usize| (j * room) as i64;
            _mm256_setr_epi64x(to(j), to(j + 1), to(j + 2), to(j + 3))
        });
        for g in (0..groups).rev() {
            for k in (0..PER_REFILL).rev() {
                for h in 0..2 {
                    let c = four(4 * h, g * PER_REFILL + k);
                    let l = _mm256_and_si256(c, all(63));
                    // As in `Bits::group`, the last length would overlap.
                    let c = if k > 0 { c } else { _mm256_xor_si256(c, l) };
                    acc[h] = _mm256_or_si256(_mm256_srlv_epi64(acc[h], l), c);
                    bits[h] = _mm256_add_epi64(bits[h], l);
                }
            }
            for h in 0..2 {
                let w = _mm256_srlv_epi64(acc[h], _mm256_sub_epi64(all(64), bits[h]));
                let (ab, cd) = (_mm256_castsi256_si128(w), _mm256_extracti128_si256::<1>(w));
                let p = std::mem::transmute::<__m256i, [usize; 4]>(to[h]).map(|x| first.add(x));
                _mm_storel_epi64(p[0].cast(), ab);
                _mm_storeh_pd(p[1].cast(), _mm_castsi128_pd(ab));
                _mm_storel_epi64(p[2].cast(), cd);
                _mm_storeh_pd(p[3].cast(), _mm_castsi128_pd(cd));
                to[h] = _mm256_add_epi64(to[h], _mm256_srli_epi64::<3>(bits[h]));
                bits[h] = _mm256_and_si256(bits[h], all(7));
            }
        }
        let acc = std::mem::transmute::<[__m256i; 2], [u64; 8]>(acc);
        let bits = std::mem::transmute::<[__m256i; 2], [u64; 8]>(bits);
        let to = std::mem::transmute::<[__m256i; 2], [usize; 8]>(to);
        let mut end = first;
        let mut sizes = [0; 17];
        for j in 0..8 {
            let mut o = Bits {
                p: first.add(to[j]),
                acc: acc[j],
                n: bits[j],
            };
            o.last(from, &part(j)[..heads[j]]);
            // Each stream moves down to the end of the one before.
            let start = first.add(j * room);
            let len = o.end().offset_from(start) as usize;
            debug_assert!(len + 8 <= room);
            start.copy_to(end, len);
            end = end.add(len);
            // The last of these is overwritten.
            sizes[2 * j..2 * j + 2].copy_from_slice(&(len as u16).to_le_bytes());
        }
        let len = end.offset_from(first) as usize;
        sizes[14..].copy_from_slice(&(len as u32).to_le_bytes()[..3]);
        dst.extend_from_slice(&sizes);
        dst.set_len(dst.len() + len);
    }
}

/// Appends two streams and returns where the second one starts. Each
/// code waits for the one before it in its stream, so writing two at once
/// takes little longer than one.
#[inline(always)]
fn write_two<C: Code>(code: C, dst: &mut Vec<u8>, syms: [&[u8]; 2]) -> usize {
    let room = syms.map(|s| stream_room(s.len()));
    dst.reserve(room[0] + room[1]);
    let start = dst.len();
    // Groups that both have, taken from their ends.
    let least = syms[0].len().min(syms[1].len());
    let both = least.saturating_sub(C::FIRST) / PER_REFILL * PER_REFILL;
    let [(rest_a, a), (rest_b, b)] = syms.map(|s| s.split_at(s.len() - both));
    // SAFETY: the bytes after `len` were just reserved, and each stream
    // stays in its room: every group moves its pointer by the whole bytes
    // among at most 55 + 7 bits, and all symbols take at most 11 bits, so
    // every 8-byte store fits. All bytes up to the new length are written.
    // What is not in a rest has `C::FIRST` symbols before it.
    unsafe {
        let p = dst.as_mut_ptr().add(start);
        let mut out = [Bits::new(p), Bits::new(p.add(room[0]))];
        let [oa, ob] = &mut out;
        for (a, b) in a.as_chunks().0.iter().zip(b.as_chunks().0).rev() {
            oa.group(code, a);
            ob.group(code, b);
        }
        oa.last(code, rest_a);
        ob.last(code, rest_b);
        let [a, b] = out.map(|o| o.end());
        let (la, lb) = (
            a.offset_from(p) as usize,
            b.offset_from(p.add(room[0])) as usize,
        );
        debug_assert!(la + 8 <= room[0] && lb + 8 <= room[1]);
        p.add(room[0]).copy_to(p.add(la), lb);
        dst.set_len(start + la + lb);
        start + la
    }
}

/// Encodes sections with up to [`CODES`] codes: which one a symbol has depends
/// on the byte before it.
pub(crate) struct AfterEncoder {
    /// Each kind's symbols; those of kinds with the same code are in the first
    /// of them.
    counts: [[u32; 256]; KINDS],
    /// The first of the kinds that have the same code as each one.
    first: [u8; KINDS],
    codes: [[u64; 256]; CODES],
}

impl Default for AfterEncoder {
    fn default() -> Self {
        AfterEncoder {
            counts: [[0; 256]; KINDS],
            first: [0; KINDS],
            codes: [[0; 256]; CODES],
        }
    }
}

/// Bits that symbols with these counts take, by their entropy, and about what
/// their code does.
#[inline(always)]
fn with_code(counts: &[u32; 256]) -> f32 {
    // c * log2(c), from the exponent of c as a float and a polynomial for its
    // mantissa, so that all of it can be done in vectors.
    let mut sum = [0f32; 8];
    let (mut n, mut used) = (0, 0);
    for eight in counts.as_chunks::<8>().0 {
        for (sum, &c) in sum.iter_mut().zip(eight) {
            let v = c as i32 as f32;
            let b = v.to_bits();
            let m = f32::from_bits(b & 0x7f_ffff | 0x3f80_0000);
            let log = (b >> 23) as i32 as f32
                + (((0.164_042_56 * m - 1.098_865_3) * m + 3.148_297_9) * m - 129.213_48);
            *sum += v * log;
            n += c;
            used += (c > 0) as u32;
        }
    }
    let all = n.max(1) as f32;
    let bits = all * all.log2() - sum.iter().sum::<f32>();
    bits + used as f32 * 3.6 + if n > 0 { 60.0 } else { 0.0 }
}

impl AfterEncoder {
    /// Plans a section for `syms`, [`MANY_FROM`] or more. Returns about how
    /// many bits it takes, and how many one code for all would.
    #[inline(always)]
    pub(crate) fn plan(&mut self, syms: &[u8]) -> (f32, f32) {
        self.counts = [[0; 256]; KINDS];
        for part in syms.chunks(syms.len().div_ceil(MANY)) {
            let mut last = 0;
            for &s in part {
                self.counts[(last >> KIND) as usize][s as usize] += 1;
                last = s;
            }
        }
        let mut all = [0; 256];
        for c in &self.counts {
            for (a, c) in all.iter_mut().zip(c) {
                *a += c;
            }
        }
        let one = with_code(&all);
        let merged = |a: &[u32; 256], b: &[u32; 256]| -> [u32; 256] {
            let mut m = *a;
            for (m, b) in m.iter_mut().zip(b) {
                *m += b;
            }
            m
        };
        // While there are too many codes, or two cost more than one for both
        // would, the two that lose the least by it become one.
        let mut bits = self.counts.each_ref().map(with_code);
        // What each two would take together.
        let mut both = [[f32::MAX; KINDS]; KINDS];
        let mut live = [true; KINDS];
        let mut left = KINDS;
        self.first = std::array::from_fn(|k| k as u8);
        for a in 0..KINDS {
            for b in 0..a {
                both[a][b] = with_code(&merged(&self.counts[a], &self.counts[b]));
            }
        }
        while left > 1 {
            let (mut best, mut pair) = (f32::MAX, (1, 0));
            for a in 0..KINDS {
                for b in 0..a {
                    let more = both[a][b] - bits[a] - bits[b];
                    if live[a] && live[b] && more < best {
                        (best, pair) = (more, (a, b));
                    }
                }
            }
            if left <= CODES && best > 0.0 {
                break;
            }
            let (a, b) = pair;
            self.counts[b] = merged(&self.counts[a], &self.counts[b]);
            bits[b] = both[a][b];
            live[a] = false;
            left -= 1;
            for first in &mut self.first {
                if *first as usize == a {
                    *first = b as u8;
                }
            }
            for c in (0..KINDS).filter(|&c| live[c] && c != b) {
                let (hi, lo) = (b.max(c), b.min(c));
                both[hi][lo] = with_code(&merged(&self.counts[b], &self.counts[c]));
            }
        }
        let bits = (0..KINDS).filter(|&k| live[k]).map(|k| bits[k]).sum();
        (bits, one)
    }

    /// Appends the section that was planned for `syms`, without its mode, which
    /// is returned, or None if `dst` would not stay shorter than `end`. See
    /// [`Encoder::encode_body`]. With `V3`, for CPUs with AVX2.
    ///
    /// # Safety
    /// The CPU must have what `V3` says.
    #[inline(always)]
    pub(crate) unsafe fn encode_body<const V3: bool>(
        &mut self,
        dst: &mut Vec<u8>,
        syms: &[u8],
        end: usize,
    ) -> Option<u8> {
        let n = syms.len();
        debug_assert!((MANY_FROM..=MAX_SECTION).contains(&n));
        let start = dst.len();
        let put = |dst: &mut Vec<u8>, b: &[u8]| {
            let fits = dst.len() + b.len() < end;
            if fits {
                dst.extend_from_slice(b);
            }
            fits
        };
        let tight = dst.capacity() - start < section_room_after(n);
        if !put(dst, &[0; 2]) {
            return None;
        }
        let mut which = [0; KINDS];
        let (mut map, mut codes) = (0u16, 0);
        for k in 0..KINDS {
            let first = self.first[k] as usize;
            if first == k {
                which[k] = codes;
                codes += 1;
                let counts = &mut self.counts[k];
                // A code has two symbols at least.
                for s in 0..2 {
                    if counts.iter().filter(|&&c| c > 0).count() < 2 {
                        counts[s] += 1;
                    }
                }
                let mut lens = [0; 256];
                code_lengths::<256, { MAX_LEN as usize }>(counts, &mut lens);
                let (head, head_len) = write_lengths(&lens);
                if !put(dst, &head[..head_len]) {
                    return None;
                }
                assign(&lens, &mut self.codes[which[k]]);
            }
            which[k] = which[first];
            map |= (which[k] as u16) << (2 * k);
        }
        dst[start..start + 2].copy_from_slice(&map.to_le_bytes());
        let code = After(which.map(|c| &self.codes[c]));
        if tight {
            if dst.len() - start + tight_size(code, syms, MANY) < n {
                return write_tight(code, dst, syms, MANY, end).then_some(MODE_AFTER);
            }
        } else {
            match V3 && dst.capacity() - dst.len() >= eight_room(n) {
                // SAFETY: the caller promises what the CPU has. The room was
                // just checked, and there are enough symbols.
                #[cfg(target_arch = "x86_64")]
                true => unsafe { write_eight(code, dst, syms) },
                _ => write_streams::<MANY>(code, dst, syms),
            }
            if dst.len() - start < n {
                return (dst.len() < end).then_some(MODE_AFTER);
            }
        }
        dst.truncate(start);
        put(dst, syms).then_some(MODE_RAW)
    }
}

/// What writing a stream of `n` symbols may touch: at most 11 bits a symbol,
/// an end mark, and room for a whole word.
fn stream_room(n: usize) -> usize {
    n * MAX_LEN as usize / 8 + 16
}

/// What writing `n` symbols in eight streams at once may touch.
fn eight_room(n: usize) -> usize {
    17 + 8 * stream_room(n.div_ceil(8))
}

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
    /// As for `flush` and for [`Code::of`].
    #[inline(always)]
    unsafe fn group(&mut self, code: impl Code, g: &[u8; PER_REFILL]) {
        // SAFETY: these are in the group, and the caller vouches for what is
        // before it.
        let code = |i: usize| unsafe { *code.of(g.as_ptr().add(i)) };
        for i in (1..PER_REFILL).rev() {
            self.put(code(i));
        }
        // Up to 62 bits are in use now, and the length in the low bits of
        // this code would overlap them. Those of the others are shifted out
        // of the way.
        let e = code(0);
        self.acc = self.acc >> (e & 63) | (e & !63);
        self.n = self.n.wrapping_add(e);
        // SAFETY: as the caller promises.
        unsafe { self.flush() }
    }

    /// Ends the stream with the symbols that come first in it.
    ///
    /// # Safety
    /// As for `flush`.
    #[inline(always)]
    unsafe fn last<C: Code>(&mut self, code: C, syms: &[u8]) {
        let (first, rest) = syms.split_at(C::FIRST.min(syms.len()));
        let (head, groups) = rest.as_rchunks();
        // SAFETY: as the caller promises. The first symbols are before all
        // others.
        unsafe {
            for g in groups.iter().rev() {
                self.group(code, g);
            }
            for s in head.iter().rev() {
                self.put(*code.of(s));
            }
            for &s in first {
                // As at the end of a group: this may be the fifth.
                let e = code.first(s);
                self.acc = self.acc >> (e & 63) | (e & !63);
                self.n = self.n.wrapping_add(e);
            }
            self.put(1 << 63 | 1);
            self.flush();
        }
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
    /// Where the next symbol's code starts in a table for several.
    code: usize,
}

/// What one lookup gives: a symbol, one or two of them, or a symbol and the
/// code of the next.
const ONE: u8 = 1;
const TWO: u8 = 2;
const AFTER: u8 = 3;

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

/// Runs `iters` rounds of five lookups on every lane. `GIVES` is what a lookup
/// gives: [`ONE`] (`x1` is `Decoder::x1`), [`TWO`] (`x2` is `Wide::pairs`) or
/// [`AFTER`] (`x1` is `Wide::after`).
///
/// # Safety
/// A round moves each `ip` down by at most 7 bytes and each `op` up by at
/// most 5 (10 with [`TWO`]); all of that must stay inside the input and output,
/// and the table must have [`LUT_SIZE`] entries, or [`CODES`] times as many.
#[inline(always)]
unsafe fn rounds<const S: usize, const GIVES: u8>(
    lanes: &mut [Lane; S],
    x1: *const u16,
    x2: *const u32,
    iters: usize,
) {
    let mut s = *lanes;
    // SAFETY: indexes are 11-bit, and where a code starts is a number below
    // CODES above that; the caller bounds the pointers.
    unsafe {
        for _ in 0..iters {
            for k in 0..PER_REFILL {
                for l in &mut s {
                    let i = (l.bits >> LUT_SHIFT) as usize;
                    if GIVES == AFTER {
                        let e = *x1.add(l.code | i);
                        l.bits <<= e & 63;
                        l.code = next_code(e);
                        *l.op.add(k) = (e >> 8) as u8;
                    } else if GIVES == TWO {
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
                if GIVES != TWO {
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
unsafe fn rounds_bmi2<const S: usize, const GIVES: u8>(
    lanes: &mut [Lane; S],
    x1: *const u16,
    x2: *const u32,
    iters: usize,
) {
    // SAFETY: same contract.
    unsafe { rounds::<S, GIVES>(lanes, x1, x2, iters) }
}

/// Where the code of the next symbol starts, from an entry of
/// [`Wide::after`].
#[inline(always)]
fn next_code(e: u16) -> usize {
    ((e & 0xC0) as usize) << (MAX_LEN - 6)
}

/// The larger table that some sections take. All decoders of a block share one,
/// since few sections need it and it is soon made again.
pub(crate) struct Wide {
    table: [u32; CODES * LUT_SIZE / 2],
    /// Counts what was made here, so that a decoder can tell if the table is
    /// still its own.
    made: u64,
}

impl Default for Wide {
    fn default() -> Self {
        Wide {
            table: [0; CODES * LUT_SIZE / 2],
            made: 0,
        }
    }
}

impl Wide {
    /// second symbol << 24 | first symbol << 16 | symbols << 8 | length, by the
    /// next 11 bits.
    fn pairs(&mut self) -> &mut [u32; LUT_SIZE] {
        self.table.first_chunk_mut().unwrap()
    }

    /// Like `Decoder::x1` for each code of a mode 5 section, with the number of
    /// the next symbol's code in bits 6 and 7.
    fn after(&mut self) -> &mut [u16] {
        // SAFETY: two u16 fit in a u32, and any bits are fine for them.
        let (_, all, _) = unsafe { self.table.align_to_mut::<u16>() };
        debug_assert_eq!(all.len(), CODES * LUT_SIZE);
        all
    }
}

/// Decodes the sections of one kind. Keep one per kind.
pub(crate) struct Decoder {
    /// symbol << 8 | length, by the next 11 bits.
    x1: [u16; LUT_SIZE],
    has_code: bool,
    /// What `Wide::made` was when this code's pairs were, or 0.
    pairs: u64,
    bmi2: bool,
    /// The code for short sections, if this kind has one.
    fixed: Option<&'static Fixed>,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            fixed: None,
            x1: [0; LUT_SIZE],
            has_code: false,
            pairs: 0,
            bmi2: crate::cpu::fast_x86(),
        }
    }
}

impl Decoder {
    /// For a kind that has a fixed code.
    pub(crate) fn with_fixed(fixed: &'static Fixed) -> Self {
        Decoder {
            fixed: Some(fixed),
            ..Self::default()
        }
    }

    /// Changes the fixed code.
    pub(crate) fn use_fixed(&mut self, fixed: &'static Fixed) {
        self.fixed = Some(fixed);
    }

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
        wide: &mut Wide,
    ) -> Result<(), Error> {
        let mode = *src.get(*at).ok_or(Error::Corrupt)?;
        *at += 1;
        let out = buf.get_mut(..n).ok_or(Error::Corrupt)?;
        self.decode_body(mode, out, src, at, wide)
    }

    /// Like [`decode`](Self::decode), but a raw section is returned in place
    /// and leaves `buf` alone.
    pub(crate) fn decode_or_borrow<'a>(
        &mut self,
        buf: &mut [u8],
        n: usize,
        src: &'a [u8],
        at: &mut usize,
        wide: &mut Wide,
    ) -> Result<Option<&'a [u8]>, Error> {
        if src.get(*at) == Some(&MODE_RAW) {
            let p = *at + 1;
            *at = p + n;
            return src.get(p..p + n).map(Some).ok_or(Error::Corrupt);
        }
        self.decode(buf, n, src, at, wide)?;
        Ok(None)
    }

    /// Reads what follows a section's mode into `out`.
    pub(crate) fn decode_body(
        &mut self,
        mode: u8,
        out: &mut [u8],
        src: &[u8],
        at: &mut usize,
        wide: &mut Wide,
    ) -> Result<(), Error> {
        let (p, n) = (*at, out.len());
        let mut codes = Codes::Own;
        match mode {
            MODE_RAW => {
                *at = p + n;
                out.copy_from_slice(src.get(p..p + n).ok_or(Error::Corrupt)?);
                return Ok(());
            }
            MODE_RLE => {
                *at = p + 1;
                out.fill(*src.get(p).ok_or(Error::Corrupt)?);
                return Ok(());
            }
            MODE_HUFF if n >= MIN_HUFF => {
                *at = p + self.read_code(src.get(p..).ok_or(Error::Corrupt)?)?;
            }
            MODE_REPEAT if n >= MIN_HUFF && self.has_code => {}
            MODE_FIXED if n >= MIN_FIXED && self.fixed.is_some() => {
                codes = Codes::Fixed(self.fixed.unwrap());
            }
            MODE_AFTER if n >= MANY_FROM => {
                let (used, first) = read_codes(src.get(p..).ok_or(Error::Corrupt)?, wide)?;
                *at = p + used;
                codes = Codes::After(first);
            }
            _ => return Err(Error::Corrupt),
        }
        self.read::<false>(codes, wide, out, src, at)
    }

    /// Reads the streams of a section. If it is `OPEN`, the last of one or two
    /// streams has no length and goes up to the end of `src`.
    #[inline(always)]
    fn read<const OPEN: bool>(
        &mut self,
        codes: Codes,
        wide: &mut Wide,
        out: &mut [u8],
        src: &[u8],
        at: &mut usize,
    ) -> Result<(), Error> {
        match streams(out.len()) {
            MANY => self.read_streams::<MANY, OPEN>(codes, wide, out, src, at),
            FEW => self.read_streams::<FEW, OPEN>(codes, wide, out, src, at),
            _ => self.read_streams::<1, OPEN>(codes, wide, out, src, at),
        }
    }

    /// Reads a section from `Encoder::encode_open` that is not raw and goes from
    /// `p` to the end of `src`. `learnt` are the tables for its codes.
    pub(crate) fn decode_open(
        &mut self,
        mode: u8,
        out: &mut [u8],
        src: &[u8],
        mut p: usize,
        learnt: &[u16],
        wide: &mut Wide,
    ) -> Result<(), Error> {
        let codes = match mode {
            _ if out.is_empty() => return Err(Error::Corrupt),
            MODE_RLE => {
                out.fill(*src.get(p).ok_or(Error::Corrupt)?);
                return if p + 1 == src.len() {
                    Ok(())
                } else {
                    Err(Error::Corrupt)
                };
            }
            MODE_HUFF => {
                p += self.read_code(src.get(p..).ok_or(Error::Corrupt)?)?;
                Codes::Own
            }
            MODE_LEARNT => Codes::Learnt(learnt),
            _ => return Err(Error::Corrupt),
        };
        self.read::<true>(codes, wide, out, src, &mut p)?;
        if p == src.len() {
            Ok(())
        } else {
            Err(Error::Corrupt)
        }
    }

    fn read_code(&mut self, src: &[u8]) -> Result<usize, Error> {
        let (used, lens) = read_lengths(src)?;
        lens.fill(&mut self.x1, |_| 0);
        self.has_code = true;
        self.pairs = 0;
        Ok(used)
    }

    /// Pairs up symbols whose codes fit in one lookup together.
    fn build_pairs(&mut self, wide: &mut Wide) {
        wide.made += 1;
        self.pairs = wide.made;
        let (x1, x2) = (&self.x1, wide.pairs());
        // What may follow a symbol depends only on the length of its code, and
        // symbols with equal lengths stand together, so the second halves are
        // made once for each length.
        let mut seconds = [0u32; LUT_SIZE];
        let mut made = 0;
        let mut at = 0;
        while at < LUT_SIZE {
            let e = x1[at] as u32;
            // The code is complete, so this is 1 to MAX_LEN, and the entries of
            // a symbol end inside the table.
            let l = (e & 15).clamp(1, MAX_LEN);
            let n = 1usize << (MAX_LEN - l);
            let seconds = &mut seconds[..n];
            if l != made {
                made = l;
                for (s, b) in seconds.iter_mut().zip(x1.iter().step_by(1 << l)) {
                    let b = *b as u32;
                    let both = l + (b & 15);
                    *s = if both <= MAX_LEN {
                        (b >> 8) << 24 | 2 << 8 | both
                    } else {
                        1 << 8 | l
                    };
                }
            }
            let first = (e >> 8) << 16;
            let Some(to) = x2.get_mut(at..at + n) else {
                break;
            };
            for (x, s) in to.iter_mut().zip(seconds) {
                *x = *s | first;
            }
            at += n;
        }
    }

    fn read_streams<const S: usize, const OPEN: bool>(
        &mut self,
        codes: Codes,
        wide: &mut Wide,
        out: &mut [u8],
        src: &[u8],
        at: &mut usize,
    ) -> Result<(), Error> {
        let mut ends = [0; S];
        let first;
        if S == MANY {
            first = *at + 2 * (S - 1) + 3;
            let head = src.get(*at..first).ok_or(Error::Corrupt)?;
            let mut p = first;
            for (end, len) in ends.iter_mut().zip(head.as_chunks().0) {
                p += u16::from_le_bytes(*len) as usize;
                *end = p;
            }
            let t = &head[2 * (S - 1)..];
            let all = t[0] as usize | (t[1] as usize) << 8 | (t[2] as usize) << 16;
            ends[S - 1] = first + all;
        } else {
            let mut p = *at;
            for end in &mut ends[..if OPEN { S - 1 } else { S }] {
                let h = src.get(p..).ok_or(Error::Corrupt)?;
                let (len, k) = varint::get(h).ok_or(Error::Corrupt)?;
                // No stream of so few symbols is longer.
                if len > MANY_FROM as u64 {
                    return Err(Error::Corrupt);
                }
                p += k;
                *end = len as usize;
            }
            first = p;
            for end in &mut ends {
                p += *end;
                *end = p;
            }
            if OPEN {
                ends[S - 1] = src.len();
            }
        }
        *at = ends[S - 1];
        let src = src.get(..ends[S - 1]).ok_or(Error::Corrupt)?;
        if first >= 8 {
            return self.read_lanes(codes, wide, out, src, first, ends);
        }
        // The first words of a stream are read with what is before it.
        let mut buf = [0; 8 + 2 * MANY_FROM];
        let part = buf.get_mut(8..8 + src.len()).ok_or(Error::Corrupt)?;
        part.copy_from_slice(src);
        let src = &buf[..8 + src.len()];
        self.read_lanes(codes, wide, out, src, 8 + first, ends.map(|e| 8 + e))
    }

    /// Reads streams that end at `ends`, the first of which starts at `first`,
    /// with at least 8 bytes before it.
    fn read_lanes<const S: usize>(
        &mut self,
        codes: Codes,
        wide: &mut Wide,
        out: &mut [u8],
        src: &[u8],
        first: usize,
        ends: [usize; S],
    ) -> Result<(), Error> {
        let n = out.len();
        let q = n.div_ceil(S);
        let all = src.len() - first;
        // Two symbols a lookup pays for its table on long sections of short
        // codes: about 20,000 symbols at 4.5 bits, 8,000 at 3 bits.
        let saved = (11 * n as isize) / 2 - 8 * all as isize;
        let own = matches!(codes, Codes::Own);
        let have = |own: &Self, wide: &Wide| own.pairs > 0 && own.pairs == wide.made;
        if saved > 20_000 && own && !have(self, wide) {
            self.build_pairs(wide);
        }
        let use_pairs = saved > 0 && own && have(self, wide);
        let p2 = wide.pairs().as_ptr();
        // Where the code of a first symbol starts.
        let mut code = 0;
        let x1: &[u16] = match codes {
            Codes::Own => &self.x1,
            Codes::Fixed(f) => &f.x1,
            Codes::After(first) => {
                code = first;
                wide.after()
            }
            Codes::Learnt(tables) => {
                assert!(tables.len() == CODES * LUT_SIZE);
                code = FIRST_CLASS * LUT_SIZE;
                tables
            }
        };
        let after = matches!(codes, Codes::After(_) | Codes::Learnt(_));

        let base = src.as_ptr();
        let out_base = out.as_mut_ptr();
        let mut starts = [0usize; S];
        let mut lanes = [Lane {
            ip: base,
            bits: 0,
            op: out_base,
            code,
        }; S];
        let mut p = first;
        for j in 0..S {
            starts[j] = p;
            if ends[j] <= p || ends[j] > src.len() || src[ends[j] - 1] == 0 {
                return Err(Error::Corrupt);
            }
            p = ends[j];
            let taken = src[p - 1].leading_zeros() + 1;
            let w = u64::from_le_bytes(src[p - 8..p].try_into().unwrap());
            lanes[j] = Lane {
                // SAFETY: p >= first >= 8 and p <= src.len().
                ip: unsafe { base.add(p - 8) },
                bits: (w | 1) << taken,
                // SAFETY: this is within `out` or one past it.
                op: unsafe { out_base.add((j * q).min(n)) },
                code,
            };
        }
        let lane_end = |j: usize| ((j + 1) * q).min(n);
        let step = if use_pairs {
            2 * PER_REFILL
        } else {
            PER_REFILL
        };
        let p1 = x1.as_ptr();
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
                    match (self.bmi2, use_pairs, after) {
                        #[cfg(target_arch = "x86_64")]
                        (true, _, true) => rounds_bmi2::<$s, AFTER>($lanes, p1, p2, $iters),
                        #[cfg(target_arch = "x86_64")]
                        (true, true, _) => rounds_bmi2::<$s, TWO>($lanes, p1, p2, $iters),
                        #[cfg(target_arch = "x86_64")]
                        (true, ..) => rounds_bmi2::<$s, ONE>($lanes, p1, p2, $iters),
                        (_, _, true) => rounds::<$s, AFTER>($lanes, p1, p2, $iters),
                        (_, true, _) => rounds::<$s, TWO>($lanes, p1, p2, $iters),
                        _ => rounds::<$s, ONE>($lanes, p1, p2, $iters),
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
                let e = x1[l.code | (l.bits >> LUT_SHIFT) as usize];
                l.code = if after { next_code(e) } else { 0 };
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

/// The code or codes of a section.
#[derive(Clone, Copy)]
enum Codes<'a> {
    /// The one that the decoder holds.
    Own,
    Fixed(&'static Fixed),
    /// Several, in `Wide::after`, and where there the one for a first symbol
    /// starts.
    After(usize),
    /// Those of all classes; see `learnt`.
    Learnt(&'a [u16]),
}

/// Reads the codes of a mode 5 section. Returns the bytes used and where the code
/// of a first symbol starts.
#[inline(never)]
fn read_codes(src: &[u8], wide: &mut Wide) -> Result<(usize, usize), Error> {
    wide.made += 1;
    let map = u16::from_le_bytes(*src.first_chunk().ok_or(Error::Corrupt)?);
    let code = |kind: usize| map >> (2 * kind) & 3;
    let codes = 1 + (0..KINDS).map(code).max().unwrap_or(0) as usize;
    let mut at = 2;
    for table in wide.after().as_chunks_mut().0.iter_mut().take(codes) {
        let (used, lens) = read_lengths(&src[at..])?;
        lens.fill(table, |s| code(s >> KIND) << 6);
        at += used;
    }
    Ok((at, code(0) as usize * LUT_SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    /// Both ways to make a code agree.
    #[test]
    fn codes_for_all_symbols() {
        let mut r = Rng::new(31);
        for case in 0..2000 {
            let most = 2 << (case % 15);
            let few = 1 + r.below(256);
            let mut counts: [u32; 256] = std::array::from_fn(|_| match r.below(256) < few {
                true => 1 + r.below(most),
                false => 1,
            });
            if case % 3 == 0 {
                counts[r.below(256) as usize] = 1 << 16 | r.below(1 << 16);
            }
            let mut a = [0; 256];
            code_lengths::<256, { MAX_LEN as usize }>(&counts, &mut a);
            let code = Sorted::new(&counts);
            let (mut codes, mut table) = ([0; 256], [0; LUT_SIZE]);
            code.codes(&mut codes);
            code.fill(&mut table, |s| (s as u16 & 3) << 6);
            let b = codes.map(|c| c as u8);
            assert_eq!(a, b, "{counts:?}");
            for (s, c) in codes.iter().enumerate() {
                let (from, l) = ((c >> LUT_SHIFT) as usize, *c as usize & 63);
                let e = ((s as u16) << 8) | (s as u16 & 3) << 6 | l as u16;
                assert!(table[from..from + (LUT_SIZE >> l)].iter().all(|&x| x == e));
            }
        }
    }

    fn put_lengths(dst: &mut Vec<u8>, lens: &[u8; 256]) {
        let (bytes, n) = write_lengths(lens);
        dst.extend_from_slice(&bytes[..n]);
    }

    /// An encoder, three that use the code for newer CPUs, and a decoder.
    #[derive(Default)]
    struct Coders(Encoder, [Encoder; 3], Decoder, Wide);

    impl Coders {
        /// Codes and decodes a section. Returns it. All encoders must write
        /// the same.
        fn check(&mut self, syms: &[u8], quick: bool) -> Vec<u8> {
            let n = syms.len();
            let mut enc = vec![0; 8]; // the decoder needs bytes before it
            // SAFETY: this asks nothing of the CPU.
            unsafe { self.0.encode::<false>(&mut enc, syms, 9, quick) };
            // Writing eight streams at once takes more room than they need.
            let [tight, others @ ..] = &mut self.1;
            for (e, room) in others.iter_mut().zip([0, 2 * n + 1000]) {
                let mut same = Vec::with_capacity(8 + room);
                same.resize(8, 0);
                // SAFETY: `V3` is used only if the CPU has it.
                unsafe {
                    match crate::cpu::fast_x86() {
                        true => e.encode::<true>(&mut same, syms, 9, quick),
                        false => e.encode::<false>(&mut same, syms, 9, quick),
                    }
                }
                assert!(same == enc, "{n} symbols, {room} to spare");
            }
            // With no room to spare, and with a byte less than it takes.
            let before = tight.clone();
            for end in [enc.len(), enc.len() + 1] {
                *tight = before.clone();
                let mut same = Vec::with_capacity(end);
                let room = same.capacity();
                same.resize(9, 0);
                // SAFETY: this asks nothing of the CPU.
                let mode = unsafe { tight.encode_body::<false>(&mut same, syms, 9, quick, end) };
                assert_eq!(mode.is_some(), end > enc.len(), "{n} symbols");
                if let Some(mode) = mode {
                    same[8] = mode;
                    assert!(same == enc, "{n} symbols, none to spare");
                }
                assert_eq!(same.capacity(), room);
            }
            let mut out = vec![0; n];
            let mut at = 8;
            self.2
                .decode(&mut out, n, &enc, &mut at, &mut self.3)
                .expect("decode");
            assert_eq!(at, enc.len());
            assert!(out == syms, "{n} symbols");
            assert!(enc.len() - 8 <= n + 1);
            enc.split_off(8)
        }
    }

    /// Returns the coded size.
    fn round_trip(syms: &[u8], quick: bool) -> usize {
        let mut p = Coders::default();
        let n = p.check(syms, quick).len();
        // Again, so that the second section can repeat the code.
        assert!(p.check(syms, quick).len() <= n);
        n
    }

    /// Symbols below `alpha`, the lower ones more often the larger `shape`.
    fn skewed(r: &mut Rng, n: usize, alpha: u32, shape: f64) -> Vec<u8> {
        let top = alpha as f64 - 1.0;
        (0..n)
            .map(|_| (r.exp() * alpha as f64 / shape).min(top) as u8)
            .collect()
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
        let around = [
            MIN_HUFF,
            MANY_FROM,
            SAMPLE_FROM,
            2 * SAMPLE_FROM,
            8 * SAMPLE_FROM,
        ];
        let sizes = [0usize, 1, 2, 63, 100, 1000, 100_000, MAX_SECTION];
        let sizes = sizes.into_iter().chain(around.map(|n| n - 1));
        for n in sizes.chain(around).chain(around.map(|n| n + 1)) {
            for alpha in [1u32, 2, 3, 16, 64, 256] {
                for shape in [4.0, 40.0] {
                    let syms = skewed(&mut r, n, alpha, shape);
                    for quick in [false, true] {
                        round_trip(&syms, quick);
                    }
                }
            }
        }
    }

    /// Sections of all kinds one after another, some of which can repeat a
    /// code while others cannot.
    #[test]
    fn mixed_sections() {
        let mut r = Rng::new(4);
        for quick in [false, true] {
            let mut p = Coders::default();
            let mut modes = [0; 4];
            let mut last = Vec::new();
            for _ in 0..400 {
                let top = 6 + r.below(10);
                let n = r.below(1 << top) as usize;
                let mut syms = match r.below(4) {
                    0 => (0..n).map(|_| r.next() as u8).collect(),
                    1 => vec![r.next() as u8; n],
                    2 => {
                        let alpha = 2 + r.below(255);
                        skewed(&mut r, n, alpha, 6.0)
                    }
                    _ => last,
                };
                if n > 0 && r.below(4) == 0 && !syms.is_empty() {
                    let at = r.below(syms.len() as u32) as usize;
                    syms[at] = r.next() as u8;
                }
                modes[p.check(&syms, quick)[0] as usize] += 1;
                last = syms;
            }
            assert!(modes.iter().all(|&m| m > 5), "{modes:?}");
        }
    }

    /// Short sections of symbols like those that the fixed codes were made for.
    #[test]
    fn fixed_codes() {
        let mut r = Rng::new(21);
        for fixed in &crate::fixed::FIXED {
            // Each symbol as often as its code says.
            let likely: Vec<u8> = (fixed.x1.iter()).map(|&e| (e >> 8) as u8).collect();
            let encoders = [(); 4].map(|_| Encoder::with_fixed(fixed));
            let [a, b, c, d] = encoders;
            let mut p = Coders(a, [b, c, d], Decoder::with_fixed(fixed), Wide::default());
            let mut plain = Decoder::with_fixed(fixed).plain();
            let w = &mut Wide::default();
            let mut used = 0;
            for n in (0..300).chain((300..6000).step_by(97)) {
                let syms: Vec<u8> = (0..n)
                    .map(|_| likely[r.below(LUT_SIZE as u32) as usize])
                    .collect();
                let coded = p.check(&syms, r.below(2) == 0);
                used += (coded[0] == MODE_FIXED) as u32;
                // Nothing is in front of it here, and the end has to be right.
                let mut out = vec![0; n];
                let mut at = 0;
                assert_eq!(plain.decode(&mut out, n, &coded, &mut at, w), Ok(()));
                assert!(out == syms && at == coded.len());
                if coded[0] == MODE_FIXED {
                    let short = &coded[..coded.len() - 1];
                    assert!(plain.decode(&mut out, n, short, &mut 0, w).is_err());
                    let mut other = coded.clone();
                    other[1] ^= 1;
                    assert!(plain.decode(&mut out, n, &other, &mut 0, w).is_err() || out != syms);
                }
                p.0.reset();
                p.1.iter_mut().for_each(Encoder::reset);
            }
            assert!(used > 200, "{used}");
        }
    }

    /// With `quick`, a short section is coded only if that is worth the time.
    #[test]
    fn small_savings_do_not_count() {
        let mut r = Rng::new(9);
        let mut left = 0;
        for _ in 0..3000 {
            let n = 1 + r.below(1500) as usize;
            let (alpha, shape) = (1 + r.below(200), 1.0 + r.below(6) as f64);
            let syms = skewed(&mut r, n, alpha, shape);
            let [exact, quick] = [false, true].map(|quick| Coders::default().check(&syms, quick));
            if quick == exact {
                assert!(quick[0] != MODE_HUFF || quick.len() + QUICK_GAIN <= n);
            } else {
                // Sizes are reckoned a few bytes too large.
                assert!(quick[0] == MODE_RAW && exact.len() + QUICK_GAIN + 8 > n);
                left += 1;
            }
        }
        assert!((100..1000).contains(&left), "{left}");
    }

    /// Bytes that a sample misses need a code too, wherever they are, and that
    /// must not cost much.
    #[test]
    fn rare_bytes_get_codes() {
        let mut r = Rng::new(5);
        for (n, step) in [(4101, 13), (8492, 29), (32_845, 301)] {
            let common: Vec<u8> = (0..n).map(|_| b'a' + r.below(5) as u8).collect();
            for at in (0..n).step_by(step).chain(n - 40..n) {
                let mut syms = common.clone();
                syms[at] = r.next() as u8;
                syms[(at + 31) % n] = r.next() as u8;
                let exact = round_trip(&syms, false);
                assert!(round_trip(&syms, true) <= exact + exact / 50);
            }
            // Every byte, most of them once.
            let mut syms = common;
            let at = r.below(n as u32 - 256) as usize;
            for s in 0..=255 {
                syms[at + s as usize] = s;
            }
            let exact = round_trip(&syms, false);
            assert!(round_trip(&syms, true) <= exact + exact / 50);
        }
    }

    /// Where the sample is nothing like the rest, the section must still not
    /// grow, and what follows must not use a code that was not kept.
    #[test]
    fn samples_can_mislead() {
        let mut r = Rng::new(6);
        for n in [8000, 30_000, 100_000] {
            let mut p = Coders::default();
            let good = skewed(&mut r, n, 100, 20.0);
            let mut seen = vec![false; n];
            let mut at = 0;
            for step in sample_steps(n).iter().cycle() {
                match seen.get_mut(at..at + 8) {
                    Some(group) => group.fill(true),
                    None => break,
                }
                at += step;
            }
            let mut bad = |sampled: u8, others: u8| -> Vec<u8> {
                seen.iter()
                    .map(|&seen| r.next() as u8 & if seen { sampled } else { others })
                    .collect()
            };
            assert_eq!(p.check(&good, true)[0], MODE_HUFF);
            assert_eq!(p.check(&good, true)[0], MODE_REPEAT);
            let mode = p.check(&bad(1, 255), true)[0];
            // Only the sparsest sample leaves enough bytes with bad codes.
            if n == 100_000 {
                assert_eq!(mode, MODE_RAW);
                // The code that was dropped would do for this.
                assert_eq!(p.check(&bad(1, 1)[..400], true)[0], MODE_HUFF);
            }
            // The other way round: only the sample is hard to code.
            p.check(&bad(255, 1), true);
        }
    }

    /// All columns of a table count, however long its rows are.
    #[test]
    fn samples_see_all_columns() {
        let mut r = Rng::new(8);
        for (n, rows) in [(6000, 10..60), (20_000, 20..90), (100_000, 45..130)] {
            for row in rows {
                // Eight columns of noise, which is what the sample sees first,
                // and digits in all the others.
                let syms: Vec<u8> = (0..n)
                    .map(|i| match i % row {
                        0..8 => r.next() as u8,
                        _ => b'0' + r.below(10) as u8,
                    })
                    .collect();
                let [exact, quick] =
                    [false, true].map(|quick| Coders::default().check(&syms, quick).len());
                assert!(
                    quick <= exact + exact / 10,
                    "{n} bytes, rows of {row}: {quick} instead of {exact}"
                );
            }
        }
    }

    /// Lengths by symbol, as they were written.
    fn read_back(coded: &[u8]) -> [u8; 256] {
        let (used, all) = read_lengths(coded).unwrap();
        assert_eq!(used, coded.len());
        let mut lens = [0; 256];
        for &x in &all.syms[..all.n] {
            lens[x as usize & 255] = (x >> 8) as u8;
        }
        let count = |l: usize| lens.iter().filter(|&&x| x as usize == l).count() as u32;
        assert!((1..16).all(|l| all.counts[l] == count(l)));
        // The table says the same as the codes.
        let (mut table, mut want) = ([0; LUT_SIZE], [0; LUT_SIZE]);
        all.fill(&mut table, |s| (s as u16 & 3) << 6);
        canonical(&lens, MAX_LEN, |s, l, c| {
            let first = (c << (MAX_LEN - l)) as usize;
            let e = (s << 8) as u16 | (s as u16 & 3) << 6 | l as u16;
            want[first..first + (1 << (MAX_LEN - l))].fill(e);
        });
        assert_eq!(table, want);
        lens
    }

    /// The size of the best code without a limit.
    fn best(counts: &[u32]) -> u64 {
        let mut nodes: Vec<u64> = counts
            .iter()
            .map(|&c| c as u64)
            .filter(|&c| c > 0)
            .collect();
        let mut bits = 0;
        while nodes.len() > 1 {
            nodes.sort_unstable_by(|a, b| b.cmp(a));
            let two = nodes.pop().unwrap() + nodes.pop().unwrap();
            nodes.push(two);
            bits += two;
        }
        bits
    }

    /// Codes for all kinds of counts are complete and as short as they can
    /// be, their lengths can be read back, and both ways to number them agree.
    #[test]
    fn code_building() {
        let mut r = Rng::new(7);
        let mut limited = 0;
        for case in 0..5000 {
            let mut counts = [0u32; 256];
            // Runs of absent symbols of every length from none on.
            let (wide, deep) = (r.below(9), r.below(20));
            let gap = r.below(1 << wide) as usize;
            let mut s = r.below(20) as usize;
            while s < 256 {
                counts[s] = 1 + (r.below(1 << deep) >> r.below(deep + 1));
                s += 1 + if r.below(3) == 0 { gap } else { 0 };
            }
            if counts.iter().filter(|&&c| c > 0).count() < 2 {
                counts[case % 254] = 1;
                counts[255] = 9;
            }
            let mut lens = [0; 256];
            let bits = code_lengths::<256, { MAX_LEN as usize }>(&counts, &mut lens);
            assert_eq!(kraft(&lens, MAX_LEN), LUT_SIZE as u32);
            let sum: u64 = (0..256).map(|s| counts[s] as u64 * lens[s] as u64).sum();
            assert_eq!(bits, sum);
            for a in 0..256 {
                assert_eq!(counts[a] > 0, lens[a] > 0);
                let b = r.below(256) as usize;
                assert!(counts[a] >= counts[b] || lens[a] >= lens[b] || counts[a] == 0);
            }
            let best = best(&counts);
            if bits != best {
                assert!(bits > best && lens.contains(&(MAX_LEN as u8)));
                limited += 1;
            }

            let mut coded = Vec::new();
            put_lengths(&mut coded, &lens);
            assert_eq!(read_back(&coded), lens);

            let mut codes = [0; 256];
            assign(&lens, &mut codes);
            let mut want = [0; 256];
            canonical(&lens, MAX_LEN, |s, l, c| {
                want[s] = (c as u64) << (64 - l) | l as u64;
            });
            assert_eq!(codes, want);
        }
        assert!((500..4500).contains(&limited), "{limited}");
    }

    /// Runs of absent symbols around the limits of what one symbol can say.
    #[test]
    fn runs_of_absent_symbols() {
        for run in (0..13).chain(135..150).chain(250..=254) {
            for first in [0, 1, 2] {
                let Some(last) = Some(first + run + 1).filter(|&s| s < 256) else {
                    continue;
                };
                let mut lens = [0; 256];
                (lens[first], lens[last]) = (1, 1);
                let mut coded = Vec::new();
                put_lengths(&mut coded, &lens);
                assert_eq!(read_back(&coded), lens);
            }
        }
        // One length for all: a code with a single symbol.
        let lens = [8; 256];
        let mut coded = Vec::new();
        put_lengths(&mut coded, &lens);
        assert!(coded.len() < 42);
        assert_eq!(read_back(&coded), lens);
    }

    /// A section planned with codes by the symbol before, from all writers.
    fn after(syms: &[u8]) -> (Vec<u8>, f32, f32) {
        let mut e = AfterEncoder::default();
        let (many, one) = e.plan(syms);
        let mut enc = Vec::with_capacity(20 + 2 * section_room_after(syms.len()));
        enc.resize(9, 0);
        // SAFETY: this asks nothing of the CPU.
        enc[8] = unsafe { e.encode_body::<false>(&mut enc, syms, usize::MAX) }.unwrap();
        let (n, full) = (enc.len(), 9 + 2 * section_room_after(syms.len()));
        for (room, end) in [(full, n + 1), (full, n), (n + 1, n + 1), (n, n)] {
            let mut same = Vec::with_capacity(room);
            same.resize(9, 0);
            let before = same.capacity();
            assert_eq!(e.plan(syms), (many, one));
            // SAFETY: `V3` is used only if the CPU has it.
            let mode = unsafe {
                match crate::cpu::fast_x86() {
                    true => e.encode_body::<true>(&mut same, syms, end),
                    false => e.encode_body::<false>(&mut same, syms, end),
                }
            };
            assert_eq!(mode.is_some(), end > n);
            if let Some(mode) = mode {
                same[8] = mode;
                assert!(same == enc, "{} symbols in {room} bytes", syms.len());
            }
            assert_eq!(same.capacity(), before);
        }
        (enc, many, one)
    }

    /// Symbols that depend on the kind of the one before.
    fn chained(r: &mut Rng, n: usize, alpha: u32) -> Vec<u8> {
        let mut last = 0;
        (0..n)
            .map(|_| {
                let x = (r.exp() * alpha as f64 / 9.0).min(255.0) as u32;
                last = (x + (last as u32 >> KIND) * 77) as u8;
                last
            })
            .collect()
    }

    #[test]
    fn codes_by_the_symbol_before() {
        let mut r = Rng::new(21);
        let mut w = Wide::default();
        let mut decoders = [Decoder::default(), Decoder::default().plain()];
        let (mut fewer, mut most) = (0, 0);
        for case in 0..300 {
            let n = match case % 20 {
                0 => MANY_FROM,
                1 => MAX_SECTION,
                _ => MANY_FROM + r.below(1 << (8 + case % 9)) as usize,
            };
            let alpha = 1 + r.below(250);
            let syms = match case % 4 {
                0 => skewed(&mut r, n, alpha, 6.0),
                1 => vec![r.next() as u8; n],
                _ => chained(&mut r, n, alpha),
            };
            let (enc, many, one) = after(&syms);
            assert!(enc.len() - 8 <= n + 1);
            if enc[8] == MODE_AFTER {
                // A symbol takes less than a bit more than foreseen, and there
                // are never more codes than fit.
                let bits = (enc.len() - 8) as f32 * 8.0;
                assert!(bits < many + n as f32 + 1500.0, "{bits} {many}");
                fewer += (many + many / 64.0 < one) as usize;
                let map = u16::from_le_bytes([enc[9], enc[10]]);
                most = most.max((0..KINDS).map(|k| map >> (2 * k) & 3).max().unwrap());
            }
            for d in &mut decoders {
                let (mut out, mut at) = (vec![0; n], 8);
                d.decode(&mut out, n, &enc, &mut at, &mut w)
                    .expect("decode");
                assert!(out == syms && at == enc.len());
            }
        }
        assert!(fewer > 50 && most == CODES as u16 - 1, "{fewer} {most}");
    }

    /// The symbols a stream starts with are written last, when up to seven bits still
    /// wait. All that fit at once may have the longest codes.
    #[test]
    fn rare_symbols_start_streams() {
        let mut r = Rng::new(22);
        let mut w = Wide::default();
        let mut decoders = [Decoder::default(), Decoder::default().plain()];
        // Codes for which most symbols are rare, as `learnt` has them.
        let mut counts = [1; 256];
        for c in b'a'..=b'p' {
            counts[c as usize] = 600;
        }
        let code = Sorted::new(&counts);
        let (mut codes, mut tables) = ([[0; 256]; CODES], vec![0; CODES * LUT_SIZE]);
        for (codes, table) in codes.iter_mut().zip(tables.as_chunks_mut().0) {
            code.codes(codes);
            code.fill(table, |s| (CLASS[s] as u16) << 6);
        }
        let mut several = 0;
        for case in 0..2000 {
            let n = match case % 3 {
                0 => 2 + r.below(200) as usize,
                1 => 200 + r.below(600) as usize,
                _ => MANY_FROM + r.below(1000 << (case % 7)) as usize,
            };
            let mut syms: Vec<u8> = (0..n)
                .map(|_| b'a' + (r.exp() * 3.0).min(15.0) as u8)
                .collect();
            for part in syms.chunks_mut(n.div_ceil(streams(n))) {
                for s in part.iter_mut().take(6) {
                    // Half the time of the kind that the others are of.
                    *s = match case % 2 {
                        0 => 128 + r.below(128) as u8,
                        _ => b'q' + r.below(15) as u8,
                    };
                }
            }
            let mut e = Encoder::default();
            let mut enc = Vec::new();
            // SAFETY: this asks nothing of the CPU.
            let mode = unsafe { e.encode_open::<false>(&mut enc, &syms, Some(&codes), 0) };
            if crate::cpu::fast_x86() {
                let mut same = Vec::new();
                // SAFETY: the CPU has what it takes.
                let m = unsafe { e.encode_open::<true>(&mut same, &syms, Some(&codes), 0) };
                assert!(m == mode && same == enc, "{n}");
            }
            if mode != MODE_RAW {
                for d in &mut decoders {
                    let mut out = vec![0; n];
                    let done = d.decode_open(mode, &mut out, &enc, 0, &tables, &mut w);
                    assert!(done.is_ok() && out == syms, "{n} symbols, mode {mode}");
                }
            }
            if n < MANY_FROM {
                continue;
            }
            let (enc, ..) = after(&syms);
            several += (enc[8] == MODE_AFTER) as u32;
            for d in &mut decoders {
                let (mut out, mut at) = (vec![0; n], 8);
                let done = d.decode(&mut out, n, &enc, &mut at, &mut w);
                assert!(done.is_ok() && out == syms, "{n} symbols, mode {}", enc[8]);
            }
        }
        assert!(several > 100, "{several}");
    }

    /// Damaged sections with several codes: no panic, and both decoders agree.
    #[test]
    fn garbage_after_garbage() {
        let mut r = Rng::new(22);
        let mut w = Wide::default();
        let mut decoders = [Decoder::default(), Decoder::default().plain()];
        let n = 3000;
        let (seed, ..) = after(&chained(&mut r, n, 90));
        assert_eq!(seed[8], MODE_AFTER);
        for _ in 0..50_000 {
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                let far = if r.below(2) == 0 { 300 } else { src.len() };
                let at = 8 + r.below(far.min(src.len()) as u32 - 8) as usize;
                src[at] = r.next() as u8;
            }
            if r.below(8) == 0 {
                src.truncate(8 + r.below(src.len() as u32 - 8) as usize);
            }
            let src = src.into_boxed_slice();
            let [a, b] = decoders.each_mut().map(|d| {
                let mut out = vec![0; n];
                let result = d.decode(&mut out, n, &src, &mut 8, &mut w);
                result.map(|()| out)
            });
            assert_eq!(a, b);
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
        round_trip(&syms, false);
        round_trip(&syms, true);
    }

    #[test]
    fn near_entropy() {
        let mut r = Rng::new(3);
        let syms: Vec<u8> = (0..100_000).map(|_| r.below(16) as u8).collect();
        // 4 bits a symbol: 50,000 bytes.
        for quick in [false, true] {
            assert!(round_trip(&syms, quick) <= 50_000 * 101 / 100);
        }
    }

    #[test]
    fn garbage_never_panics() {
        let mut r = Rng::new(9);
        let mut d = Decoder::default();
        let mut w = Wide::default();
        let mut buf = vec![0; 4000];
        for n in [130usize, 3000] {
            let mut e = Encoder::default();
            let mut seed = vec![0; 8];
            let syms: Vec<u8> = (0..n).map(|_| (r.exp() * 6.0).min(200.0) as u8).collect();
            // SAFETY: this asks nothing of the CPU.
            unsafe { e.encode::<false>(&mut seed, &syms, 9, false) };
            for _ in 0..100_000 {
                let mut src = seed.clone();
                for _ in 0..1 + r.below(4) {
                    let at = 8 + r.below(src.len() as u32 - 8) as usize;
                    src[at] = r.next() as u8;
                }
                if r.below(8) == 0 {
                    src.truncate(8 + r.below(src.len() as u32 - 8) as usize);
                }
                let _ = d.decode(&mut buf, n, &src, &mut 8, &mut w);
            }
        }
    }
}
