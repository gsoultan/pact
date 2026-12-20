//! pact's balanced engine: LZ77 with repeat offsets and lazy matching,
//! entropy-coded with tANS.
//!
//! A block is coded on its own. Its body is:
//!
//! ```text
//! varint literal count, varint sequence count
//! literals                                    (literal section, see fse)
//! if any sequences:
//!   literal-length, match-length, offset tables  (fse headers)
//!   u32 length, one backward bit stream
//! ```
//!
//! A sequence copies `lit_len` literals, then `match_len` bytes from `offset`
//! back. Offset values 1 to 3 name the three most recent offsets; larger
//! values are the offset plus 3.
//!
//! The bit stream starts (from its end) with the literal-length, offset and
//! match-length states. For each sequence the decoder reads the offset,
//! match-length and literal-length extra bits, then updates the
//! literal-length, match-length and offset states.

use crate::Error;
use crate::bitio::{BackBits, BitWriter, Short};
use crate::fse::{self, EncTable};
use crate::huff;
use crate::varint;

const MIN_MATCH: usize = 4;
const CODE_MAX_LOG: u32 = 9;
const WILD: usize = 16;

/// Copies 16 bytes from `from` to `to` within `b`.
#[inline(always)]
fn copy16(b: &mut [u8], from: usize, to: usize) {
    let t: [u8; WILD] = b[from..from + WILD].try_into().unwrap();
    b[to..to + WILD].copy_from_slice(&t);
}

/// Copies `n` bytes in 16-byte chunks, writing up to 15 bytes past `n`.
///
/// # Safety
/// `src` must be readable and `dst` writable for `n` rounded up to 16 bytes,
/// and the two ranges must not overlap.
#[inline(always)]
unsafe fn wild_copy(src: *const u8, dst: *mut u8, n: usize) {
    let mut i = 0;
    loop {
        // SAFETY: the caller guarantees both ranges for ceil16(n) bytes.
        unsafe { std::ptr::copy_nonoverlapping(src.add(i), dst.add(i), WILD) };
        i += WILD;
        if i >= n {
            break;
        }
    }
}

/// Copies the `ml`-byte match `off` back from position `at` of `out`,
/// writing up to 2*WILD bytes past its end.
///
/// # Safety
/// `out` must be writable for `at + ml + 2*WILD` bytes and `off` must be in
/// `1..=at`.
#[inline(always)]
unsafe fn match_copy(out: *mut u8, at: usize, off: usize, ml: usize) {
    // SAFETY: all reads are from out[at-off..at+ml] and all writes to
    // out[at..at+ml+2*WILD], which the caller guarantees.
    unsafe {
        let dst = out.add(at);
        let src = out.add(at - off);
        if off >= WILD {
            wild_copy(src, dst, ml);
        } else if off >= 8 {
            let mut i = 0;
            while i < ml {
                std::ptr::copy_nonoverlapping(src.add(i), dst.add(i), 8);
                i += 8;
            }
        } else {
            // Short period: lay down 8 bytes one at a time, then copy 8-byte
            // chunks from a whole number of periods back, at least 8.
            for i in 0..8 {
                *dst.add(i) = *src.add(i);
            }
            let p = off * 8usize.div_ceil(off);
            let mut i = 8;
            while i < ml {
                std::ptr::copy_nonoverlapping(dst.add(i).sub(p), dst.add(i), 8);
                i += 8;
            }
        }
    }
}

/// The strongest level.
pub const MAX_LEVEL: u32 = 9;

/// Match-finder settings for one level.
#[derive(Clone, Copy)]
struct Params {
    hash_log: u32,
    chain_log: u32, // 0 for none
    depth: u32,
    lazy: u32, // 0 greedy, 1 lazy, 2 lazy2
    hash_len: u32,
    skip: u32, // step = 1 + (i - anchor) >> skip; 0 for none
}

const fn p(
    hash_log: u32,
    chain_log: u32,
    depth: u32,
    lazy: u32,
    hash_len: u32,
    skip: u32,
) -> Params {
    Params {
        hash_log,
        chain_log,
        depth,
        lazy,
        hash_len,
        skip,
    }
}

/// Levels 2 to 4 use the double-fast strategy (depth 0 with a second
/// table); 5 and up use hash chains with lazy matching.
const LEVELS: [Params; 10] = [
    p(15, 0, 0, 0, 6, 6), // 0 unused, same as 1
    p(15, 0, 0, 0, 6, 6),
    p(16, 15, 0, 0, 0, 7),
    p(17, 16, 0, 0, 0, 8),
    p(18, 17, 0, 0, 0, 10),
    p(17, 18, 8, 1, 4, 0),
    p(18, 19, 16, 2, 4, 0),
    p(18, 20, 32, 2, 4, 0),
    p(19, 21, 128, 2, 4, 0),
    p(20, 22, 1024, 2, 4, 0),
];

// A value v is sent as a code and extra bits. Values below 16 are their own
// code. Larger ones put the position of the top bit and the bit below it in
// the code, and send the rest of the bits as extras.

#[inline(always)]
fn value_code(v: u32) -> u8 {
    if v < 16 {
        return v as u8;
    }
    let hb = 31 - v.leading_zeros();
    (16 + (hb - 4) * 2 + ((v >> (hb - 1)) & 1)) as u8
}

/// The largest code a 32-bit value needs.
const MAX_CODE: u8 = 16 + (31 - 4) * 2 + 1;

/// The value of a code with zero extra bits, and how many extra bits follow.
#[inline(always)]
const fn code_base(code: u8) -> (u32, u32) {
    if code < 16 {
        return (code as u32, 0);
    }
    let c = (code - 16) as u32;
    let hb = c / 2 + 4;
    ((2 | (c & 1)) << (hb - 1), hb - 1)
}

/// `code_base` for every byte; codes above MAX_CODE map to a sentinel that
/// the decoder rejects.
const CODE_TABLE: [(u32, u32); 256] = {
    let mut t = [(0, 32); 256];
    let mut c = 0;
    while c <= MAX_CODE as usize {
        t[c] = code_base(c as u8);
        c += 1;
    }
    t
};

#[inline(always)]
fn load32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

#[inline(always)]
fn load64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

/// Counts equal bytes at `a` and `b` (`a < b`), stopping at `end`.
#[inline(always)]
fn match_len(src: &[u8], a: usize, b: usize, end: usize) -> usize {
    let mut n = 0;
    while b + n + 8 <= end {
        let x = load64(src, a + n) ^ load64(src, b + n);
        if x != 0 {
            return n + (x.trailing_zeros() >> 3) as usize;
        }
        n += 8;
    }
    while b + n < end && src[a + n] == src[b + n] {
        n += 1;
    }
    n
}

#[inline(always)]
fn gain(ml: usize, off: usize) -> isize {
    (ml * 4) as isize - (usize::BITS - off.leading_zeros()) as isize
}

/// Compresses blocks. Keep one per thread to reuse its tables.
pub struct Encoder {
    p: Params,
    head: Vec<u32>,
    chain: Vec<u32>,
    lits: Vec<u8>,
    seqs: Vec<Seq>,
    counts: Box<[[u32; 256]; 3]>,
    lit_enc: huff::LitEncoder,
    tables: Box<[EncTable; 3]>,
}

/// One sequence as the encoder stores it: codes and values.
#[derive(Clone, Copy)]
struct Seq {
    ll: u32,
    ml: u32,
    ov: u32,
    lc: u8,
    mc: u8,
    oc: u8,
}

impl Encoder {
    /// An encoder for a level from 1 to [`MAX_LEVEL`]; others are clamped.
    pub fn new(level: u32) -> Self {
        Encoder {
            p: LEVELS[level.clamp(1, MAX_LEVEL) as usize],
            head: Vec::new(),
            chain: Vec::new(),
            lits: Vec::new(),
            seqs: Vec::new(),
            counts: Box::new([[0; 256]; 3]),
            lit_enc: huff::LitEncoder::default(),
            tables: Box::default(),
        }
    }

    #[inline(always)]
    fn hash<const HL: u32>(&self, src: &[u8], i: usize) -> usize {
        let hl = self.p.hash_log;
        (match HL {
            4 => (load32(src, i).wrapping_mul(2_654_435_761) >> (32 - hl)) as u64,
            5 => (load64(src, i) << 24).wrapping_mul(889_523_592_379) >> (64 - hl),
            _ => (load64(src, i) << 16).wrapping_mul(227_718_039_650_203) >> (64 - hl),
        }) as usize
    }

    fn reset(&mut self) {
        let hs = 1usize << self.p.hash_log;
        self.head.clear();
        self.head.resize(hs, 0);
        if self.p.chain_log > 0 {
            self.chain.resize(1usize << self.p.chain_log, 0);
            if self.p.depth == 0 {
                // Double fast uses `chain` as a hash table: clear it too.
                self.chain.fill(0);
            }
        }
        self.lits.clear();
        self.seqs.clear();
        for c in self.counts.iter_mut() {
            c.fill(0);
        }
    }

    /// Adds position `i` to the tables and returns the previous head (pos+1,
    /// 0 for none).
    #[inline(always)]
    fn insert<const HL: u32, const CHAIN: bool>(&mut self, src: &[u8], i: usize) -> u32 {
        let h = self.hash::<HL>(src, i);
        let prev = self.head[h];
        if CHAIN {
            let m = self.chain.len() - 1;
            self.chain[i & m] = prev;
        }
        self.head[h] = (i + 1) as u32;
        prev
    }

    /// The best match at `i`, as (length, offset); inserts `i`.
    #[inline(always)]
    fn find<const HL: u32, const CHAIN: bool>(
        &mut self,
        src: &[u8],
        i: usize,
        end: usize,
        rep: usize,
    ) -> (usize, usize) {
        let (mut ml, mut off) = (0, 0);
        if i >= rep && load32(src, i) == load32(src, i - rep) {
            ml = 4 + match_len(src, i - rep + 4, i + 4, end);
            off = rep;
        }
        let mut cand = self.insert::<HL, CHAIN>(src, i) as isize - 1;
        let cur = load32(src, i);
        if !CHAIN {
            if cand >= 0 {
                let c = cand as usize;
                if load32(src, c) == cur {
                    let l = 4 + match_len(src, c + 4, i + 4, end);
                    if l > ml {
                        ml = l;
                        off = i - c;
                    }
                }
            }
            return (ml, off);
        }
        let window = self.chain.len();
        let mask = window - 1;
        let mut d = self.p.depth;
        while d > 0 && cand >= 0 && i - (cand as usize) < window {
            let c = cand as usize;
            if (ml < 4 || (i + ml < end && src[c + ml] == src[i + ml])) && load32(src, c) == cur {
                let l = 4 + match_len(src, c + 4, i + 4, end);
                if l > ml {
                    ml = l;
                    off = i - c;
                    if i + ml >= end {
                        break;
                    }
                }
            }
            let next = self.chain[c & mask] as isize - 1;
            if next >= cand {
                break;
            }
            cand = next;
            d -= 1;
        }
        (ml, off)
    }

    /// Appends the coded block for `src` to `dst`. Returns false, leaving
    /// `dst` as it was, if the block does not shrink.
    pub fn encode(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        if self.p.depth == 0 && self.p.chain_log > 0 {
            return self.encode_dfast(dst, src);
        }
        match (self.p.hash_len, self.p.chain_log > 0) {
            (4, true) => self.encode_with::<4, true>(dst, src),
            (5, false) => self.encode_with::<5, false>(dst, src),
            (6, false) => self.encode_with::<6, false>(dst, src),
            (hl, chain) => unreachable!("no level uses hash length {hl} with chain {chain}"),
        }
    }

    #[inline(never)]
    fn encode_with<const HL: u32, const CHAIN: bool>(
        &mut self,
        dst: &mut Vec<u8>,
        src: &[u8],
    ) -> bool {
        self.reset();
        let n = src.len();
        let end = n;
        // Last position a match may start: leaves room for 8-byte loads.
        let limit = n.saturating_sub(8);
        let mut rep = [1usize, 4, 8];
        let (mut anchor, mut i) = (0usize, 0usize);

        while i < limit {
            let (mut ml, mut off) = self.find::<HL, CHAIN>(src, i, end, rep[0]);
            if ml < MIN_MATCH {
                let mut step = 1;
                if self.p.skip > 0 {
                    step += (i - anchor) >> self.p.skip;
                }
                i += step;
                continue;
            }
            // Lazy evaluation: a better match one byte on wins.
            let mut l = 0;
            while l < self.p.lazy && i + 1 < limit {
                let (ml2, off2) = self.find::<HL, CHAIN>(src, i + 1, end, rep[0]);
                if ml2 >= MIN_MATCH && gain(ml2, off2) > gain(ml, off) + 4 {
                    i += 1;
                    ml = ml2;
                    off = off2;
                    l += 1;
                    continue;
                }
                break;
            }
            // Extend backward over the literals.
            while i > anchor && i - off > 0 && src[i - 1] == src[i - off - 1] {
                i -= 1;
                ml += 1;
            }
            self.push_match(src, anchor, i, ml, off, &mut rep);

            // Index positions inside the match.
            let stop = i + ml;
            if CHAIN {
                let mut j = i + 1;
                while j < stop && j < limit {
                    self.insert::<HL, CHAIN>(src, j);
                    j += 1;
                }
            } else if stop - 2 < limit && stop - 2 > i {
                self.insert::<HL, CHAIN>(src, stop - 2);
            }
            i = stop;
            anchor = i;
        }
        self.finish(dst, src, anchor)
    }

    /// Codes the literals and sequences gathered for `src`, the last
    /// literals starting at `anchor`.
    fn finish(&mut self, dst: &mut Vec<u8>, src: &[u8], anchor: usize) -> bool {
        let n = src.len();
        self.lits.extend_from_slice(&src[anchor..]);

        let start = dst.len();
        varint::put(dst, self.lits.len() as u64);
        varint::put(dst, self.seqs.len() as u64);
        self.lit_enc.encode(dst, &self.lits);
        if !self.seqs.is_empty() {
            let n = self.seqs.len();
            for (t, c) in self.tables.iter_mut().zip(self.counts.iter()) {
                t.build(c, n, CODE_MAX_LOG);
                t.write_header(dst);
            }
            let len_at = dst.len();
            dst.extend_from_slice(&[0; 4]);
            {
                let [tl, tm, to] = &*self.tables;
                let mut w = BitWriter::new(dst);
                let (mut sl, mut sm, mut so) = (tl.start(), tm.start(), to.start());
                // Written last-first; the decoder reads in the opposite order.
                for q in self.seqs.iter().rev() {
                    to.put(&mut so, q.oc, &mut w);
                    tm.put(&mut sm, q.mc, &mut w);
                    tl.put(&mut sl, q.lc, &mut w);
                    for (c, v) in [(q.lc, q.ll), (q.mc, q.ml), (q.oc, q.ov)] {
                        let (base, nb) = code_base(c);
                        w.write(v - base, nb);
                    }
                }
                tm.finish(sm, &mut w);
                to.finish(so, &mut w);
                tl.finish(sl, &mut w);
                w.close();
            }
            let xl = (dst.len() - len_at - 4) as u32;
            dst[len_at..len_at + 4].copy_from_slice(&xl.to_le_bytes());
        }
        if dst.len() - start >= n {
            dst.truncate(start);
            return false;
        }
        true
    }

    /// Records a match at `i`, mapping its offset to a value and keeping the
    /// repeat list in order.
    #[inline(always)]
    fn push_match(
        &mut self,
        src: &[u8],
        anchor: usize,
        i: usize,
        ml: usize,
        off: usize,
        rep: &mut [usize; 3],
    ) {
        let ov = if off == rep[0] {
            1
        } else if off == rep[1] {
            rep.swap(0, 1);
            2
        } else if off == rep[2] {
            *rep = [rep[2], rep[0], rep[1]];
            3
        } else {
            *rep = [off, rep[0], rep[1]];
            off as u32 + 3
        };
        self.emit(src, anchor, i, (ml - MIN_MATCH) as u32, ov);
    }

    /// The "double fast" strategy: a table of 8-byte hashes for long matches
    /// and one of 5-byte hashes for short ones, greedy, no chains. It uses
    /// `head` for the long table and `chain` for the short one.
    #[inline(never)]
    fn encode_dfast(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        self.reset();
        let n = src.len();
        let limit = n.saturating_sub(8);
        let (ll, sl) = (self.p.hash_log, self.p.chain_log);
        let hl =
            |i: usize| (load64(src, i).wrapping_mul(0xCF1B_BCDC_B7A5_6463) >> (64 - ll)) as usize;
        let hs =
            |i: usize| ((load64(src, i) << 24).wrapping_mul(889_523_592_379) >> (64 - sl)) as usize;
        let mut rep = [1usize, 4, 8];
        let (mut anchor, mut i) = (0usize, 0usize);
        while i < limit {
            let (h_l, h_s) = (hl(i), hs(i));
            let cl = self.head[h_l] as usize;
            let cs = self.chain[h_s] as usize;
            self.head[h_l] = (i + 1) as u32;
            self.chain[h_s] = (i + 1) as u32;
            let (mut ml, off);
            let r = rep[0];
            if i + 1 >= r && load32(src, i + 1 - r) == load32(src, i + 1) {
                // Repeat offset one byte on: cheap and common.
                i += 1;
                ml = 4 + match_len(src, i - r + 4, i + 4, n);
                off = r;
            } else if cl > 0 && load64(src, cl - 1) == load64(src, i) {
                ml = 8 + match_len(src, cl - 1 + 8, i + 8, n);
                off = i + 1 - cl;
            } else if cs > 0 && load32(src, cs - 1) == load32(src, i) {
                // A short match; a long one starting a byte later wins.
                let h1 = hl(i + 1);
                let c1 = self.head[h1] as usize;
                self.head[h1] = (i + 2) as u32;
                if c1 > 0 && load64(src, c1 - 1) == load64(src, i + 1) {
                    i += 1;
                    ml = 8 + match_len(src, c1 - 1 + 8, i + 8, n);
                    off = i + 1 - c1;
                } else {
                    ml = 4 + match_len(src, cs - 1 + 4, i + 4, n);
                    off = i + 1 - cs;
                }
            } else {
                i += 1 + ((i - anchor) >> self.p.skip.max(1));
                continue;
            }
            while i > anchor && i - off > 0 && src[i - 1] == src[i - off - 1] {
                i -= 1;
                ml += 1;
            }
            self.push_match(src, anchor, i, ml, off, &mut rep);
            let stop = i + ml;
            // Index a few positions of the match so later data can find it.
            for j in [i + 2, stop - 2, stop - 1] {
                if j < limit && j > i {
                    self.head[hl(j)] = (j + 1) as u32;
                    self.chain[hs(j)] = (j + 1) as u32;
                }
            }
            i = stop;
            anchor = i;
            // Matches often resume at the second offset right away.
            while i < limit && i >= rep[1] && load32(src, i) == load32(src, i - rep[1]) {
                let r = rep[1];
                let ml = 4 + match_len(src, i - r + 4, i + 4, n);
                self.push_match(src, anchor, i, ml, r, &mut rep);
                let stop = i + ml;
                for j in [i, stop - 2] {
                    if j < limit {
                        self.head[hl(j)] = (j + 1) as u32;
                        self.chain[hs(j)] = (j + 1) as u32;
                    }
                }
                i = stop;
                anchor = i;
            }
        }
        self.finish(dst, src, anchor)
    }

    #[inline(always)]
    fn emit(&mut self, src: &[u8], from: usize, to: usize, mlv: u32, ov: u32) {
        let ll = (to - from) as u32;
        if ll <= 16 && from + 16 <= src.len() {
            // Short runs: copy a fixed 16 bytes, then drop the excess.
            let chunk: &[u8; 16] = src[from..from + 16].try_into().unwrap();
            let at = self.lits.len();
            self.lits.extend_from_slice(chunk);
            self.lits.truncate(at + ll as usize);
        } else {
            self.lits.extend_from_slice(&src[from..to]);
        }
        let q = Seq {
            ll,
            ml: mlv,
            ov,
            lc: value_code(ll),
            mc: value_code(mlv),
            oc: value_code(ov),
        };
        self.counts[0][q.lc as usize] += 1;
        self.counts[1][q.mc as usize] += 1;
        self.counts[2][q.oc as usize] += 1;
        self.seqs.push(q);
    }
}

#[derive(Clone, Copy, Default)]
struct SeqEntry {
    base: u32,
    extra: u8,
    nb_bits: u8,
    new_state: u16,
}

/// Expands blocks. Keep one per thread to reuse its buffers.
#[derive(Default)]
pub struct Decoder {
    lit_dec: huff::LitDecoder,
    lits: Vec<u8>,
    tables: [Vec<SeqEntry>; 3],
    norm: Vec<u16>,
    spread: Vec<u8>,
}

impl Decoder {
    /// Decodes the block `src` into `out`, which must be exactly the block's
    /// raw length.
    #[inline(never)]
    pub fn decode(&mut self, out: &mut [u8], src: &[u8]) -> Result<(), Error> {
        let raw_len = out.len();
        let (n_lit, k) = varint::get(src).ok_or(Error::Corrupt)?;
        if n_lit > raw_len as u64 {
            return Err(Error::Corrupt);
        }
        let mut p = k;
        let (n_seq, k) = varint::get(&src[p..]).ok_or(Error::Corrupt)?;
        if n_seq > (raw_len / MIN_MATCH + 1) as u64 {
            return Err(Error::Corrupt);
        }
        p += k;
        let (n_lit, n_seq) = (n_lit as usize, n_seq as usize);
        // Slack past the literals lets short copies move 16 bytes at once.
        self.lits.resize(n_lit + WILD, 0);
        p += self.lit_dec.decode(&mut self.lits[..n_lit], &src[p..])?;
        let lits = &self.lits[..];
        if n_seq == 0 {
            if p != src.len() || n_lit != raw_len {
                return Err(Error::Corrupt);
            }
            out.copy_from_slice(&lits[..n_lit]);
            return Ok(());
        }

        let mut logs = [0u32; 3];
        for (t, lg) in self.tables.iter_mut().zip(logs.iter_mut()) {
            let (tl, used) = fse::read_header(
                src.get(p..).ok_or(Error::Corrupt)?,
                CODE_MAX_LOG,
                &mut self.norm,
            )?;
            p += used;
            *lg = tl;
            t.clear();
            t.resize(1 << tl, SeqEntry::default());
            let mut bad = false;
            fse::build_dec(&self.norm, tl, &mut self.spread, |u, sym, nb, ns| {
                let (base, extra) = CODE_TABLE[sym as usize];
                bad |= extra >= 32;
                t[u] = SeqEntry {
                    base,
                    extra: extra as u8,
                    nb_bits: nb,
                    new_state: ns,
                };
            });
            if bad {
                return Err(Error::Corrupt);
            }
        }
        let xl = u32::from_le_bytes(src.get(p..p + 4).ok_or(Error::Corrupt)?.try_into().unwrap())
            as usize;
        p += 4;
        if xl != src.len() - p {
            return Err(Error::Corrupt);
        }
        let mut short: Short = [0; 8];
        let mut r = BackBits::new(&src[p..], &mut short)?;
        let [t_l, t_m, t_o] = &self.tables;
        let (m_l, m_m, m_o) = (t_l.len() - 1, t_m.len() - 1, t_o.len() - 1);
        let mut sl = r.read(logs[0]) as usize;
        let mut so = r.read(logs[2]) as usize;
        let mut sm = r.read(logs[1]) as usize;

        let mut rep = [1usize, 4, 8];
        let (mut lp, mut op) = (0usize, 0usize);
        for _ in 0..n_seq {
            let el = t_l[sl & m_l];
            let em = t_m[sm & m_m];
            let eo = t_o[so & m_o];
            // One refill leaves at least 57 bits: enough for the offset extra
            // (at most 30). Lengths and states usually fit too; refill only
            // when they might not.
            r.refill();
            let ov = (eo.base + r.read(eo.extra as u32)) as usize;
            // Lengths are below 1 << 26, so each extra is at most 24 bits and
            // both fit in a fresh window.
            if r.unread() < (em.extra + el.extra) as i32 {
                r.refill();
            }
            let ml = (em.base + r.read(em.extra as u32)) as usize + MIN_MATCH;
            let ll = (el.base + r.read(el.extra as u32)) as usize;
            if r.unread() < 3 * CODE_MAX_LOG as i32 {
                r.refill();
            }
            sl = el.new_state as usize + r.read(el.nb_bits as u32) as usize;
            sm = em.new_state as usize + r.read(em.nb_bits as u32) as usize;
            so = eo.new_state as usize + r.read(eo.nb_bits as u32) as usize;

            let off = match ov {
                0 => return Err(Error::Corrupt),
                1 => rep[0],
                2 => {
                    rep.swap(0, 1);
                    rep[0]
                }
                3 => {
                    rep = [rep[2], rep[0], rep[1]];
                    rep[0]
                }
                _ => {
                    rep = [ov - 3, rep[0], rep[1]];
                    rep[0]
                }
            };
            // Fast path: everything in bounds with room for 16-byte
            // over-copies. Checked once here; the copies use raw pointers.
            let lit_end = op + ll;
            if lit_end + ml + 2 * WILD <= raw_len && ll <= n_lit - lp && off <= lit_end && off != 0
            {
                // SAFETY: `lits` has WILD bytes of slack past n_lit and
                // lp + ll <= n_lit, so reading ll rounded up to 16 stays
                // inside it. Writes end before lit_end + ml + 2*WILD, which is
                // within `out`, and match sources lie in out[..lit_end + ml]
                // because off <= lit_end.
                unsafe {
                    wild_copy(lits.as_ptr().add(lp), out.as_mut_ptr().add(op), ll);
                    match_copy(out.as_mut_ptr(), lit_end, off, ml);
                }
                lp += ll;
                op = lit_end + ml;
                continue;
            }
            if ll > n_lit - lp || ll > raw_len - op {
                return Err(Error::Corrupt);
            }
            if ll <= WILD && op + WILD <= raw_len {
                out[op..op + WILD].copy_from_slice(&lits[lp..lp + WILD]);
            } else {
                out[op..op + ll].copy_from_slice(&lits[lp..lp + ll]);
            }
            lp += ll;
            op += ll;
            if off > op || ml > raw_len - op {
                return Err(Error::Corrupt);
            }
            let from = op - off;
            if off >= WILD && op + ml + WILD <= raw_len {
                // Whole 16-byte chunks; the tail past op+ml is overwritten later.
                let mut j = 0;
                while j < ml {
                    copy16(out, from + j, op + j);
                    j += WILD;
                }
            } else if off >= ml {
                out.copy_within(from..from + ml, op);
            } else {
                // Overlapping copy: repeat the period, doubling each pass so
                // every chunk is a whole number of periods.
                let mut done = 0;
                while done < ml {
                    let c = (ml - done).min(done + off);
                    out.copy_within(from..from + c, op + done);
                    done += c;
                }
            }
            op += ml;
        }
        if r.remaining() != 0 || sl | sm | so != 0 || n_lit - lp != raw_len - op {
            return Err(Error::Corrupt);
        }
        out[op..].copy_from_slice(&lits[lp..n_lit]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    fn corpus() -> Vec<Vec<u8>> {
        let mut r = Rng::new(5);
        let rnd: Vec<u8> = (0..50_000).map(|_| r.next() as u8).collect();
        let text = b"the quick brown fox jumps over the lazy dog. ".repeat(2000);
        let words: [&[u8]; 10] = [
            b"alpha", b"beta", b"gamma", b"delta", b"pact", b"zstd", b" ", b"\n", b"{", b"}",
        ];
        let mut mixed = Vec::new();
        while mixed.len() < 200_000 {
            mixed.extend_from_slice(words[r.below(10) as usize]);
        }
        vec![
            vec![],
            vec![1],
            b"abc".to_vec(),
            vec![7; 100_000],
            rnd,
            text,
            mixed,
            include_bytes!("lz.rs").to_vec(),
        ]
    }

    #[test]
    fn round_trips_every_level() {
        let mut d = Decoder::default();
        for level in 1..=MAX_LEVEL {
            let mut e = Encoder::new(level);
            for (ci, src) in corpus().iter().enumerate() {
                let mut enc = Vec::new();
                if !e.encode(&mut enc, src) {
                    continue;
                }
                let mut out = vec![0; src.len()];
                d.decode(&mut out, &enc)
                    .unwrap_or_else(|_| panic!("level {level} case {ci}"));
                assert_eq!(&out, src, "level {level} case {ci}");
            }
        }
    }

    #[test]
    fn codes_invert() {
        let mut v = 0u32;
        while v < 1 << 22 {
            let c = value_code(v);
            let (base, nb) = code_base(c);
            assert!(v - base < 1 << nb || nb == 0 && v == base, "v={v}");
            v += 1 + v / 1000;
        }
    }

    #[test]
    fn garbage_never_panics() {
        let mut r = Rng::new(11);
        let mut e = Encoder::new(5);
        let mut d = Decoder::default();
        let seeds: Vec<(Vec<u8>, usize)> = corpus()[1..7]
            .iter()
            .filter_map(|s| {
                let mut enc = Vec::new();
                e.encode(&mut enc, s).then_some((enc, s.len()))
            })
            .collect();
        for _ in 0..20_000 {
            let (seed, n) = &seeds[r.below(seeds.len() as u32) as usize];
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                let at = r.below(src.len() as u32) as usize;
                src[at] = r.next() as u8;
            }
            if r.below(4) == 0 {
                src.truncate(r.below(src.len() as u32) as usize);
            }
            let mut out = vec![0; *n];
            let _ = d.decode(&mut out, &src);
        }
    }

    #[test]
    fn random_round_trips() {
        let mut r = Rng::new(13);
        let mut d = Decoder::default();
        for _ in 0..3000 {
            let level = 1 + r.below(MAX_LEVEL);
            let n = r.below(5000) as usize;
            let alpha = 1 + r.below(8);
            let mut src: Vec<u8> = (0..n).map(|_| r.below(alpha) as u8).collect();
            if n > 100 && r.below(2) == 0 {
                let (a, b) = (r.below(n as u32 / 2) as usize, n / 2);
                src.copy_within(a..a + n / 4, b);
            }
            let mut enc = Vec::new();
            if !Encoder::new(level).encode(&mut enc, &src) {
                continue;
            }
            let mut out = vec![0; n];
            d.decode(&mut out, &enc).expect("decode");
            assert_eq!(out, src);
        }
    }
}
