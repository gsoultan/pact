//! A context-mixing run coder for Burrows-Wheeler output.
//!
//! Sorted text is mostly runs, so the coder works a run at a time. A run is
//! three things: a yes/no answer to "is it the byte from before the last
//! run?", the byte itself as two 16-way symbols if the answer is no, and its
//! length as one more 16-way symbol, sometimes with a few plain bits.
//!
//! Each 16-way symbol is predicted by four adaptive frequency rows, each
//! looking at a different context, added up with weights that learn which
//! rows to trust. The yes/no answer mixes three counters the same way in
//! the logistic domain. The probabilities drive a range asymmetric numeral
//! system (rANS). Its decoder needs no division, but it reads symbols in the
//! reverse of the order they were written, so the encoder collects a chunk
//! of runs and writes it back to front. The decoder runs the same model, so
//! it follows every step.

use crate::bwt;

// --- frequencies -----------------------------------------------------------

/// Probabilities are out of `1 << F_BITS`.
const F_BITS: u32 = 15;
const TOTAL: u32 = 1 << F_BITS;
/// What a row adds up to. The 16 left over give every symbol a count of one.
const ROW_SUM: i16 = (TOTAL - 16) as i16;

/// Sixteen cumulative frequencies: entry `i` covers the symbols below `i`.
/// Entries never decrease and stay in `0..=ROW_SUM`.
#[derive(Clone, Copy)]
#[repr(align(32))]
struct Row([i16; 16]);

/// All sixteen symbols equally likely.
const FLAT: Row = {
    let mut t = [0; 16];
    let mut i = 0;
    while i < 16 {
        t[i] = (i as i32 * ROW_SUM as i32 / 16) as i16;
        i += 1;
    }
    Row(t)
};

/// `STEP[s]` is the row that is certain of symbol `s`.
static STEP: [Row; 16] = {
    let mut t = [Row([0; 16]); 16];
    let mut s = 0;
    while s < 16 {
        let mut i = s + 1;
        while i < 16 {
            t[s].0[i] = ROW_SUM;
            i += 1;
        }
        s += 1;
    }
    t
};

/// Trust in each of the four rows behind a symbol. A set adds up to at most
/// `W_ONE`, so a mix of rows never exceeds `ROW_SUM`.
type Weights = [u16; 4];
const W_MIN: u32 = 32;
const W_ONE: u32 = (1 << 16) - 4 * W_MIN - 256;
const W_RATE: u32 = 3;
const W_START: Weights = [(W_ONE / 4) as u16; 4];

/// The mix of four rows, with the total as entry 16: symbol `s` owns
/// `f[s]..f[s + 1]`, which is never empty.
#[inline(always)]
fn mix(q: [&Row; 4], w: &Weights) -> [u16; 17] {
    let mut f = [TOTAL as u16; 17];
    for (i, f) in f[..16].iter_mut().enumerate() {
        let part = |k: usize| ((q[k].0[i] as u16 as u32 * w[k] as u32) >> 16) as u16;
        *f = part(0)
            .wrapping_add(part(1))
            .wrapping_add(part(2))
            .wrapping_add(part(3))
            .wrapping_add(i as u16);
    }
    f
}

/// The symbol whose span holds `v`: the last entry of `f` not above it.
#[inline(always)]
fn find(f: &[u16; 17], v: u32) -> usize {
    #[cfg(target_arch = "x86_64")]
    return find_sse2(f, v);
    #[cfg(not(target_arch = "x86_64"))]
    find_plain(f, v)
}

#[cfg(any(test, not(target_arch = "x86_64")))]
#[inline(always)]
fn find_plain(f: &[u16; 17], v: u32) -> usize {
    let mut s = 0u16;
    for &c in &f[..16] {
        s += (c as i16 <= v as i16) as u16;
    }
    (s as usize).wrapping_sub(1) & 15
}

/// The decoder waits on this for every symbol, so x86-64 gets the shortest
/// path: compare all sixteen at once and take the first that is above.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn find_sse2(f: &[u16; 17], v: u32) -> usize {
    use std::arch::x86_64::*;
    // SAFETY: SSE2 is part of x86-64, and the two unaligned loads read
    // entries 0..8 and 8..16 of a 17-entry array.
    let above = unsafe {
        let v = _mm_set1_epi16(v as i16);
        let lo = _mm_loadu_si128(f.as_ptr().cast());
        let hi = _mm_loadu_si128(f.as_ptr().add(8).cast());
        let above = _mm_packs_epi16(_mm_cmpgt_epi16(lo, v), _mm_cmpgt_epi16(hi, v));
        _mm_movemask_epi8(above) as u32
    };
    ((above | 1 << 16).trailing_zeros() as usize).wrapping_sub(1) & 15
}

/// Moves a row a step of 1/2^`R` towards certainty in `g`'s symbol.
#[inline(always)]
fn nudge<const R: u32>(q: &mut Row, g: &Row) {
    for (q, g) in q.0.iter_mut().zip(&g.0) {
        *q += (*g - *q) >> R;
    }
}

/// Codes one 16-way symbol from the rows `r` of `t` and learns from it: the
/// rows move towards the symbol, the third at rate `R` and the others at 5,
/// and the weights move towards the rows that gave it the most room.
#[inline(always)]
fn symbol<C: Coder, const N: usize, const R: u32>(
    c: &mut C,
    t: &mut [Row; N],
    w: &mut Weights,
    r: [usize; 4],
    want: usize,
) -> usize {
    const { assert!(N.is_power_of_two()) };
    let r = r.map(|x| x & (N - 1));
    let f = mix([&t[r[0]], &t[r[1]], &t[r[2]], &t[r[3]]], w);
    let s = c.symbol(&f, want) & 15;

    // p[k]: the room row k gave the symbol, times its weight.
    let top = if s == 15 { ROW_SUM } else { 0 };
    let next = (s + 1) & 15;
    let mut p = [0; 4];
    for k in 0..4 {
        let q = &t[r[k]].0;
        p[k] = (((q[next] | top) - q[s] + 1) as u32 * (w[k] as u32 >> 2)) >> 6;
    }
    let sum: u32 = p.iter().sum();
    let scale = (((W_ONE >> W_RATE) << 18) / (sum + 1)) as u64;
    for (w, p) in w.iter_mut().zip(p) {
        let old = *w as u32;
        let share = ((p as u64 * scale) >> 18) as u32;
        *w = (old - (old >> W_RATE) - 1 + share).max(W_MIN) as u16;
    }

    let g = &STEP[s];
    nudge::<5>(&mut t[r[0]], g);
    nudge::<5>(&mut t[r[1]], g);
    nudge::<R>(&mut t[r[2]], g);
    nudge::<5>(&mut t[r[3]], g);
    s
}

// --- logistic tables ---------------------------------------------------------

/// `SQUASH[x + 2048]` is `TOTAL / (1 + e^(-x/256))`, kept off the ends.
/// Constant evaluation follows IEEE 754 exactly, so every build agrees.
static SQUASH: [u16; 4096] = {
    let mut t = [0; 4096];
    let mut i = 0;
    while i < 4096 {
        let v = TOTAL as f64 * sigmoid(i as f64 - 2048.0);
        t[i] = if v < 8.0 {
            8
        } else if v > (TOTAL - 8) as f64 {
            (TOTAL - 8) as u16
        } else {
            v as u16
        };
        i += 1;
    }
    t
};

/// `STRETCH[i]` undoes the logistic function: `256 ln(p / (1 - p))` to the
/// nearest whole number, for `p = (i + 0.5) / 4096`.
static STRETCH: [i16; 4096] = {
    let mut t = [0; 4096];
    let mut x = -2047;
    let mut edge = sigmoid(x as f64 + 0.5);
    let mut i = 0;
    while i < 4096 {
        let p = (i as f64 + 0.5) / 4096.0;
        while x < 2047 && edge < p {
            x += 1;
            edge = sigmoid(x as f64 + 0.5);
        }
        t[i] = x as i16;
        i += 1;
    }
    t
};

/// `1 / (1 + e^(-x/256))`.
const fn sigmoid(x: f64) -> f64 {
    // e^y by its series at y / 2^10, then ten squarings.
    let y = -x / 256.0 / 1024.0;
    let mut e = 1.0 + y * (1.0 + y / 2.0 * (1.0 + y / 3.0 * (1.0 + y / 4.0 * (1.0 + y / 5.0))));
    let mut i = 0;
    while i < 10 {
        e *= e;
        i += 1;
    }
    1.0 / (1.0 + e)
}

// --- rANS --------------------------------------------------------------------

/// The state stays at or above this between symbols.
const LOW: u64 = 1 << 31;
/// Runs per chunk. A chunk starts with a fresh eight-byte state.
const CHUNK: u32 = 1 << 15;

/// One side of the coder. The encoder writes `want` and returns it; the
/// decoder ignores it and returns what it read.
trait Coder {
    const ENCODES: bool;
    /// One symbol with the cumulative frequencies `f`.
    fn symbol(&mut self, f: &[u16; 17], want: usize) -> usize;
    /// One yes/no answer, with probability `p` of a yes, not 0 or `TOTAL`.
    fn answer(&mut self, p: u32, want: bool) -> bool;
    /// `n` plain bits, at most `F_BITS`.
    fn bits(&mut self, n: u32, want: u32) -> u32;
    /// Starts a chunk of runs. False means the input is broken, or the output
    /// too long.
    fn chunk(&mut self) -> bool;
}

/// Collects a chunk as (start << 16 | width) spans, then writes it.
struct RansEnc<'a> {
    spans: &'a mut Vec<u32>,
    words: &'a mut Vec<u32>,
    dst: &'a mut Vec<u8>,
    /// What the length of `dst` must stay below.
    end: usize,
}

impl RansEnc<'_> {
    #[inline(always)]
    fn put(&mut self, start: u32, width: u32) {
        self.spans.push(start << 16 | width);
    }

    /// Writes the spans collected so far as one chunk. Returns false if that
    /// takes too much.
    fn finish(&mut self) -> bool {
        if self.spans.is_empty() {
            return true;
        }
        let mut x = LOW;
        self.words.clear();
        for &s in self.spans.iter().rev() {
            let (start, width) = ((s >> 16) as u64, (s & 0xffff) as u64);
            if x >= width << 48 {
                self.words.push(x as u32);
                x >>= 32;
            }
            x = ((x / width) << F_BITS) + x % width + start;
        }
        self.spans.clear();
        if self.dst.len() + 8 + 4 * self.words.len() >= self.end {
            return false;
        }
        self.dst.extend_from_slice(&x.to_le_bytes());
        for w in self.words.iter().rev() {
            self.dst.extend_from_slice(&w.to_le_bytes());
        }
        true
    }
}

impl Coder for RansEnc<'_> {
    const ENCODES: bool = true;

    #[inline(always)]
    fn symbol(&mut self, f: &[u16; 17], want: usize) -> usize {
        let (a, b) = (f[want] as u32, f[want + 1] as u32);
        self.put(a, b - a);
        want
    }

    #[inline(always)]
    fn answer(&mut self, p: u32, want: bool) -> bool {
        if want {
            self.put(0, p);
        } else {
            self.put(p, TOTAL - p);
        }
        want
    }

    #[inline(always)]
    fn bits(&mut self, n: u32, want: u32) -> u32 {
        let k = F_BITS - n;
        self.put(want << k, 1 << k);
        want
    }

    fn chunk(&mut self) -> bool {
        self.finish()
    }
}

struct RansDec<'a> {
    x: u64,
    src: &'a [u8],
    p: usize,
}

impl RansDec<'_> {
    /// Leaves the span that holds `v`. Past the end the coder reads zeros;
    /// `chunk` and the caller notice.
    #[inline(always)]
    fn leave(&mut self, start: u32, width: u32, v: u32) {
        self.x = width as u64 * (self.x >> F_BITS) + (v - start) as u64;
        if self.x < LOW {
            let w = match self.src.get(self.p..self.p + 4) {
                Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                None => 0,
            };
            self.p += 4;
            self.x = self.x << 32 | w as u64;
        }
    }

    #[inline(always)]
    fn peek(&self) -> u32 {
        self.x as u32 & (TOTAL - 1)
    }

    /// Whether every byte was read and the state is back where the encoder
    /// started.
    fn finished(&self) -> bool {
        self.p == self.src.len() && self.x == LOW
    }
}

impl Coder for RansDec<'_> {
    const ENCODES: bool = false;

    #[inline(always)]
    fn symbol(&mut self, f: &[u16; 17], _want: usize) -> usize {
        let v = self.peek();
        let s = find(f, v);
        self.leave(f[s] as u32, (f[s + 1] - f[s]) as u32, v);
        s
    }

    #[inline(always)]
    fn answer(&mut self, p: u32, _want: bool) -> bool {
        let v = self.peek();
        let yes = v < p;
        let (start, width) = if yes { (0, p) } else { (p, TOTAL - p) };
        self.leave(start, width, v);
        yes
    }

    #[inline(always)]
    fn bits(&mut self, n: u32, _want: u32) -> u32 {
        let v = self.peek();
        let k = F_BITS - n;
        self.leave(v >> k << k, 1 << k, v);
        v >> k
    }

    fn chunk(&mut self) -> bool {
        if self.x != LOW {
            return false;
        }
        let Some(b) = self.src.get(self.p..self.p + 8) else {
            return false;
        };
        self.x = u64::from_le_bytes(b.try_into().unwrap());
        self.p += 8;
        self.x >> 63 == 0 && self.x >= LOW
    }
}

// --- model ---------------------------------------------------------------------

/// Run lengths: symbol `s` is a length of `LEN_BASE[s]` plus `LEN_BITS[s]`
/// plain bits. A longer run is cut. The cut keeps output in proportion to
/// input: even one endless run costs about two bytes per 32 KiB.
const LEN_BASE: [u32; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 15, 23, 39, 71, 135, 391];
const LEN_BITS: [u32; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 8, 15];
const MAX_RUN: usize = 391 + (1 << 15) - 1;

/// A byte is spelled out with 17 rows per context: one for its high half,
/// then one for the low half after each high half.
const SPELL: usize = 17;
const HASH_BITS: u32 = 10;
const LIT_C1: usize = 0; // [last byte]
const LIT_P2: usize = 256 * SPELL; // [byte before the last spelled one]
const LIT_ANY: usize = 2 * 256 * SPELL; // no context
const LIT_HASH: usize = LIT_ANY + SPELL; // [hash of the last two bytes]
const LIT_END: usize = LIT_HASH + (SPELL << HASH_BITS);
const LIT_ROWS: usize = LIT_END.next_power_of_two();

const PAIR_BITS: u32 = 11;
const LEN_HIST: usize = 0; // [byte][its recent lengths]
const LEN_RECENT: usize = 1 << 13; // [its recent lengths][last two lengths]
const LEN_BYTE: usize = 2 << 13; // [byte][last length]
const LEN_PAIR: usize = LEN_BYTE + (1 << 12); // [hash of the byte and the byte before]
const LEN_END: usize = LEN_PAIR + (1 << PAIR_BITS);
const LEN_ROWS: usize = LEN_END.next_power_of_two();

/// How many past answers the yes/no contexts hold, as a mask.
const ASKED: usize = (1 << 6) - 1;
const ASK_PAIR: usize = 0; // [last byte][byte before it]
const ASK_LAST: usize = 1 << 16; // [last byte][last six answers]
const ASK_RUNS: usize = ASK_LAST + (1 << 14); // [last six answers][last two lengths]
const ASK_LEN: usize = ASK_RUNS + (1 << 14);
/// A counter that has seen nothing: probability one half.
const FRESH: u16 = 1 << 14;
const ASK_START: [i32; 3] = [24000; 3];

/// The adaptive state both ends keep in step. A block touches about 1.8 MB
/// of it at most, which fits the second-level cache of a current server core;
/// larger tables predict no better and miss the cache on every run.
struct Model {
    /// Bytes this block has used; the rows of the others are stale.
    seen: [bool; 256],
    /// A running average of each byte's length symbols, scaled by two.
    hist: [u8; 256],
    ask: Box<[u16; ASK_LEN]>,
    ask_w: [[i32; 3]; 16], // [last length]
    lit: Box<[Row; LIT_ROWS]>,
    lit_w: [Weights; 512], // [last byte], then [high half]
    len: Box<[Row; LEN_ROWS]>,
    len_w: [Weights; 32], // [its recent lengths]
}

fn boxed<T: Clone, const N: usize>(v: T) -> Box<[T; N]> {
    match vec![v; N].into_boxed_slice().try_into() {
        Ok(b) => b,
        Err(_) => unreachable!(),
    }
}

#[inline(always)]
fn hash<const BITS: u32>(a: usize, b: usize) -> usize {
    (((a << 8 | b) as u32).wrapping_mul(0x9E37_79B1) >> (32 - BITS)) as usize
}

impl Model {
    fn new() -> Self {
        Model {
            seen: [false; 256],
            hist: [0; 256],
            ask: boxed(FRESH),
            ask_w: [ASK_START; 16],
            lit: boxed(FLAT),
            lit_w: [W_START; 512],
            len: boxed(FLAT),
            len_w: [W_START; 32],
        }
    }

    /// Returns to the starting state; allocates nothing. Rows that belong to
    /// one byte are left for `meet`, so a small block costs little.
    fn reset(&mut self) {
        self.seen = [false; 256];
        self.hist = [0; 256];
        self.ask[ASK_RUNS..].fill(FRESH);
        self.ask_w = [ASK_START; 16];
        self.lit[LIT_ANY..LIT_END].fill(FLAT);
        self.lit_w = [W_START; 512];
        self.len[LEN_RECENT..LEN_BYTE].fill(FLAT);
        self.len[LEN_PAIR..LEN_END].fill(FLAT);
        self.len_w = [W_START; 32];
        self.meet(0);
    }

    /// Clears the rows of a byte the block has not used before.
    #[cold]
    #[inline(never)]
    fn meet(&mut self, c: usize) {
        self.seen[c] = true;
        self.ask[ASK_PAIR + (c << 8)..][..256].fill(FRESH);
        self.ask[ASK_LAST + (c << 6)..][..64].fill(FRESH);
        for base in [LIT_C1, LIT_P2] {
            self.lit[base + c * SPELL..][..SPELL].fill(FLAT);
        }
        self.len[LEN_HIST + (c << 5)..][..32].fill(FLAT);
        self.len[LEN_BYTE + (c << 4)..][..16].fill(FLAT);
    }

    /// Codes whether the next byte is the one from before the last run.
    /// `c` is the context: last byte, byte before it, last six answers and
    /// last two lengths.
    #[inline(always)]
    fn ask<C: Coder>(&mut self, coder: &mut C, c: [usize; 5], want: bool) -> bool {
        let [c1, pd, asked, l1, l2] = c;
        let at = [
            ASK_PAIR + (c1 << 8 | pd),
            ASK_LAST + (c1 << 6 | asked),
            ASK_RUNS + (asked << 8 | l1 << 4 | l2),
        ];
        let st = at.map(|i| STRETCH[(self.ask[i] >> 3) as usize & 4095] as i32);
        let w = &mut self.ask_w[l1 & 15];
        // Real weights stay small. Wrapping keeps a forged block harmless.
        let dot = st[0]
            .wrapping_mul(w[0])
            .wrapping_add(st[1].wrapping_mul(w[1]))
            .wrapping_add(st[2].wrapping_mul(w[2]))
            >> 16;
        let p = SQUASH[(dot.clamp(-2047, 2047) + 2048) as usize] as i32;
        let yes = coder.answer(p as u32, want);
        let target = if yes { TOTAL as i32 - 1 } else { 0 };
        let err = (target - p) >> 1;
        for (w, st) in w.iter_mut().zip(st) {
            *w = w.wrapping_add((st * err) >> 14);
        }
        for (i, rate) in at.into_iter().zip([4, 4, 5]) {
            let v = self.ask[i] as i32;
            self.ask[i] = (v + ((target - v) >> rate)) as u16;
        }
        yes
    }

    /// Codes a byte as its high half, then its low half.
    #[inline(always)]
    fn spell<C: Coder>(
        &mut self,
        coder: &mut C,
        (c1, pd, p2): (usize, usize, usize),
        want: usize,
    ) -> usize {
        let r = [
            LIT_C1 + c1 * SPELL,
            LIT_P2 + p2 * SPELL,
            LIT_ANY,
            LIT_HASH + hash::<HASH_BITS>(c1, pd) * SPELL,
        ];
        let (lit, w) = (&mut *self.lit, &mut self.lit_w);
        let hi = symbol::<C, LIT_ROWS, 5>(coder, lit, &mut w[c1 & 255], r, want >> 4);
        let r = r.map(|x| x + 1 + hi);
        let lo = symbol::<C, LIT_ROWS, 5>(coder, lit, &mut w[256 | hi], r, want & 15);
        hi << 4 | lo
    }
}

/// The length of the run at the start of `b`, at most `MAX_RUN`.
fn run_length(b: &[u8]) -> usize {
    let c = b[0];
    let b = &b[..b.len().min(MAX_RUN)];
    b.iter().position(|&x| x != c).unwrap_or(b.len())
}

/// Codes `buf`. The encoder reads it; the decoder writes it. Both follow the
/// same path through the model. Returns false if the input is broken, or the
/// output too long.
#[inline(always)]
fn code<C: Coder>(m: &mut Model, coder: &mut C, buf: &mut [u8]) -> bool {
    m.reset();
    // c1 is the last run's byte and pd the one before it. p2 is what pd was
    // when a byte was last spelled out. l1 and l2 are the last two length
    // symbols and asked the last six answers.
    let (mut c1, mut pd, mut p2) = (0, 0, 0);
    let (mut l1, mut l2, mut asked) = (0, 0, 0);
    let n = buf.len();
    let (mut i, mut left) = (0, 0);
    while i < n {
        if left == 0 {
            if !coder.chunk() {
                return false;
            }
            left = CHUNK;
        }
        left -= 1;

        let want = if C::ENCODES { buf[i] as usize } else { 0 };
        let yes = m.ask(coder, [c1, pd, asked, l1, l2], want == pd);
        asked = (asked << 1 | yes as usize) & ASKED;
        let c = if yes {
            pd
        } else {
            let c = m.spell(coder, (c1, pd, p2), want);
            p2 = pd;
            if !m.seen[c] {
                m.meet(c);
            }
            c
        };

        let run = if C::ENCODES { run_length(&buf[i..]) } else { 1 } as u32;
        let want = LEN_BASE.partition_point(|&b| b <= run) - 1;
        let h = m.hist[c] as usize & 31;
        let r = [
            LEN_HIST + (c << 5 | h),
            LEN_PAIR + hash::<PAIR_BITS>(c, c1),
            LEN_RECENT + (h << 8 | l1 << 4 | l2),
            LEN_BYTE + (c << 4 | l1),
        ];
        let s = symbol::<C, LEN_ROWS, 6>(coder, &mut m.len, &mut m.len_w[h], r, want);
        let mut len = LEN_BASE[s];
        if LEN_BITS[s] != 0 {
            len += coder.bits(LEN_BITS[s], run.wrapping_sub(len));
        }
        m.hist[c] = ((h * 3 + s * 2 + 2) >> 2).min(31) as u8;
        (l2, l1) = (l1, s);

        let len = len as usize;
        if !C::ENCODES {
            if len > n - i {
                return false;
            }
            // Most runs are short; one fixed-size store is quickest.
            if len <= 16 && n - i >= 16 {
                buf[i..i + 16].fill(c as u8);
            } else {
                buf[i..i + len].fill(c as u8);
            }
        }
        i += len;
        (pd, c1) = (c1, c);
    }
    true
}

// --- block engine --------------------------------------------------------------

/// Compresses blocks with the transform and the coder above.
pub(crate) struct Encoder {
    model: Model,
    fwd: bwt::Forward,
    bwt: Vec<u8>,
    spans: Vec<u32>,
    words: Vec<u32>,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            model: Model::new(),
            fwd: bwt::Forward::default(),
            bwt: Vec::new(),
            spans: Vec::new(),
            words: Vec::new(),
        }
    }

    /// Appends the coded block for `src` to `dst`: the u32 row of each
    /// piece, then the coded transform. Returns false, leaving `dst` as it
    /// was, if the block would take `max` bytes or more.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, src: &[u8], max: usize) -> bool {
        if src.is_empty() || src.len() > bwt::MAX_BLOCK {
            return false;
        }
        self.bwt.resize(src.len(), 0);
        let mut rows = [0u32; 8];
        let rows = &mut rows[..bwt::pieces(src.len()).0];
        self.fwd.run(src, &mut self.bwt, rows);
        let at = dst.len();
        if 4 * rows.len() >= max {
            return false;
        }
        for r in rows.iter() {
            dst.extend_from_slice(&r.to_le_bytes());
        }
        self.spans.clear();
        let mut c = RansEnc {
            spans: &mut self.spans,
            words: &mut self.words,
            dst,
            end: at + max,
        };
        let fits = code(&mut self.model, &mut c, &mut self.bwt) && c.finish();
        if !fits {
            dst.truncate(at);
        }
        fits
    }
}

/// Expands blocks made by [`Encoder`].
pub(crate) struct Decoder {
    model: Model,
    bwt: Vec<u8>,
    inv: bwt::Inverse,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Decoder {
            model: Model::new(),
            bwt: Vec::new(),
            inv: bwt::Inverse::default(),
        }
    }

    /// Decodes the block `src` into `out`, which must be the block's raw
    /// length. Returns false if the block is malformed.
    pub(crate) fn decode(&mut self, out: &mut [u8], src: &[u8]) -> bool {
        if out.is_empty() || out.len() > bwt::MAX_BLOCK {
            return false;
        }
        let k = bwt::pieces(out.len()).0;
        if src.len() < 4 * k {
            return false;
        }
        // The longest run costs 15 bits, so a real block is never this small
        // for its output. Refusing early keeps a few forged bytes from
        // buying a whole block of memory and work.
        if out.len() / 32768 > src.len() {
            return false;
        }
        let mut rows = [0u32; 8];
        for (r, b) in rows.iter_mut().zip(src[..4 * k].as_chunks().0) {
            *r = u32::from_le_bytes(*b);
        }
        self.bwt.resize(out.len(), 0);
        let mut c = RansDec {
            x: LOW,
            src: &src[4 * k..],
            p: 0,
        };
        code(&mut self.model, &mut c, &mut self.bwt)
            && c.finished()
            && self.inv.run(&self.bwt, &rows[..k], out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    #[test]
    fn logistic_tables_are_right() {
        for i in 0..4096 {
            let p = (i as f64 + 0.5) / 4096.0;
            let want = ((p / (1.0 - p)).ln() * 256.0)
                .round()
                .clamp(-2047.0, 2047.0);
            assert_eq!(STRETCH[i] as f64, want, "{i}");
            let v = 32768.0 / (1.0 + (-(i as f64 - 2048.0) / 256.0).exp());
            assert_eq!(SQUASH[i], v.clamp(8.0, 32760.0) as u16, "{i}");
        }
    }

    #[test]
    fn length_symbols_cover_every_length() {
        for s in 0..15 {
            assert_eq!(LEN_BASE[s] + (1 << LEN_BITS[s]), LEN_BASE[s + 1]);
        }
        assert_eq!(LEN_BASE[15] as usize + (1 << LEN_BITS[15]) - 1, MAX_RUN);
    }

    /// Every symbol keeps room however hard the model is pushed, and the
    /// weights never add up to more than one.
    #[test]
    fn frequencies_stay_valid() {
        struct Check(u32);
        impl Coder for Check {
            const ENCODES: bool = true;
            fn symbol(&mut self, f: &[u16; 17], want: usize) -> usize {
                assert_eq!((f[0], f[16] as u32), (0, TOTAL));
                assert!(f.windows(2).all(|w| w[0] < w[1]), "{f:?}");
                for v in 0..TOTAL {
                    let s = find(f, v);
                    assert_eq!(s, find_plain(f, v));
                    assert!(f[s] as u32 <= v && v < f[s + 1] as u32);
                    if self.0 > 0 {
                        break;
                    }
                }
                self.0 = (self.0 + 1) % 64;
                want
            }
            fn answer(&mut self, _: u32, want: bool) -> bool {
                want
            }
            fn bits(&mut self, _: u32, want: u32) -> u32 {
                want
            }
            fn chunk(&mut self) -> bool {
                true
            }
        }
        let mut r = Rng::new(33);
        let mut t = [FLAT; 8];
        let mut w = [W_START; 2];
        let mut c = Check(0);
        for i in 0..200_000u32 {
            let want = match i >> 12 & 3 {
                0 => r.below(16),
                1 => 15,
                2 => 0,
                _ => r.below(2) * 15,
            } as usize;
            let set = r.below(2) as usize;
            // Rows 0..4 see everything; the others only some symbols, so
            // the rows disagree and the weights swing.
            let k = 4 * (want & 1);
            symbol::<_, 8, 6>(&mut c, &mut t, &mut w[set], [k, 1, 2, 3], want);
            assert!(w[set].iter().map(|&x| x as u32).sum::<u32>() <= W_ONE + 4 * W_MIN);
            assert!(w[set].iter().all(|&x| x as u32 >= W_MIN));
        }
    }

    #[test]
    fn blocks_round_trip() {
        let mut r = Rng::new(31);
        let mut e = Encoder::new();
        let mut d = Decoder::new();
        let mut cases: Vec<Vec<u8>> = vec![
            vec![7; 50_000],
            vec![0; 200_000],
            b"abracadabra ".repeat(3000),
            b"longer than one piece ".repeat(9000),
        ];
        for i in 0..60 {
            let n = 1 + r.below(if i % 10 == 0 { 200_000 } else { 30_000 }) as usize;
            let alpha = 1 + r.below(40);
            cases.push((0..n).map(|_| r.below(alpha) as u8).collect());
        }
        // Runs of every length around the symbol boundaries.
        let mut runs = Vec::new();
        for (i, &b) in LEN_BASE.iter().enumerate() {
            for n in [b - 1, b, b + 1] {
                runs.resize(runs.len() + n as usize, (i * 37) as u8);
                runs.push(r.next() as u8);
            }
        }
        cases.push(runs);
        for s in &cases {
            let mut enc = Vec::new();
            if !e.encode(&mut enc, s, s.len()) {
                continue;
            }
            let mut out = vec![0; s.len()];
            assert!(d.decode(&mut out, &enc));
            assert!(&out == s);
            // A fresh pair must agree with the reused one.
            let mut again = Vec::new();
            assert!(Encoder::new().encode(&mut again, s, s.len()));
            assert!(again == enc);
        }
    }

    /// The coder alone, on inputs a transform would never give it.
    #[test]
    fn any_bytes_round_trip() {
        let mut r = Rng::new(34);
        let mut m = Model::new();
        let (mut spans, mut words) = (Vec::new(), Vec::new());
        for i in 0..60 {
            let mut s = Vec::new();
            let n = r.below(if i % 20 == 0 { 300_000 } else { 20_000 }) as usize;
            while s.len() < n {
                let log = if r.below(50) == 0 { 18 } else { 5 };
                let max = 1 << r.below(log);
                s.resize(s.len() + 1 + r.below(max) as usize, r.next() as u8);
            }
            let mut dst = Vec::new();
            let mut c = RansEnc {
                spans: &mut spans,
                words: &mut words,
                dst: &mut dst,
                end: usize::MAX,
            };
            assert!(code(&mut m, &mut c, &mut s) && c.finish());
            let mut out = vec![0; s.len()];
            let mut c = RansDec {
                x: LOW,
                src: &dst,
                p: 0,
            };
            assert!(code(&mut m, &mut c, &mut out) && c.finished());
            assert!(out == s);
        }
    }

    #[test]
    fn longest_run_round_trips() {
        // The most compressible input must still pass the size check.
        let s = vec![0u8; 3 << 20];
        let mut enc = Vec::new();
        assert!(Encoder::new().encode(&mut enc, &s, s.len()));
        let mut out = vec![1; s.len()];
        assert!(Decoder::new().decode(&mut out, &enc));
        assert!(out == s);
        let mut huge = vec![0; 1 << 20];
        assert!(!Decoder::new().decode(&mut huge, &enc[..8]));
    }

    #[test]
    fn cut_or_padded_blocks_are_refused() {
        let s = b"one two three four five six ".repeat(300);
        let mut enc = Vec::new();
        assert!(Encoder::new().encode(&mut enc, &s, s.len()));
        let mut d = Decoder::new();
        let mut out = vec![0; s.len()];
        for n in 0..enc.len() {
            assert!(!d.decode(&mut out, &enc[..n]), "{n}");
        }
        enc.push(0);
        assert!(!d.decode(&mut out, &enc));
    }

    #[test]
    fn garbage_never_panics() {
        let mut r = Rng::new(32);
        let mut e = Encoder::new();
        let mut d = Decoder::new();
        for (text, rounds) in [
            (b"hello hello hello world ".repeat(200), 300),
            (b"hello hello hello world ".repeat(4000), 60),
        ] {
            let mut seed = Vec::new();
            assert!(e.encode(&mut seed, &text, text.len()));
            for _ in 0..rounds {
                let mut src = seed.clone();
                for _ in 0..1 + r.below(4) {
                    let at = r.below(src.len() as u32) as usize;
                    src[at] = r.next() as u8;
                }
                if r.below(2) == 0 {
                    src.truncate(r.below(src.len() as u32 + 1) as usize);
                }
                let mut out = vec![0; text.len()];
                let _ = d.decode(&mut out, &src);
            }
        }
    }
}
