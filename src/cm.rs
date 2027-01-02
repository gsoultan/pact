//! A context-mixing run coder for Burrows-Wheeler output.
//!
//! Sorted text is mostly runs, so the coder works a run at a time: its byte
//! as eight yes/no answers, high bit first, and its length as a few more: is
//! it 1, is it 2, and so on through sixteen classes of lengths.
//!
//! Every answer is predicted from four contexts. Each has one counter that
//! learns fast and one that learns slowly, and a small logistic mixer learns
//! how far to trust each of the eight. A last table corrects what the mixer
//! gets wrong again and again. The probability drives a binary arithmetic
//! coder. The decoder runs the same model, so it follows every step.

use crate::{bwt, lzp};

// --- logistic tables ---------------------------------------------------------

/// `SQUASH[x + 2048]` is `65536 / (1 + e^(-x/256))`, kept off the ends.
/// Constant evaluation follows IEEE 754 exactly, so every build agrees.
static SQUASH: [u16; 4096] = {
    let mut t = [0; 4096];
    let mut i = 0;
    while i < 4096 {
        let v = 65536.0 * sigmoid(i as f64 - 2048.0);
        t[i] = if v < 16.0 {
            16
        } else if v > 65520.0 {
            65520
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

// --- the predictor -----------------------------------------------------------

/// What one context knows: the probability of a yes out of 65536, twice. The
/// low half follows recent answers and the high half the longer run.
type Slot = u32;
/// Nothing seen yet.
const FRESH: Slot = 0x8000_8000;
/// Slots for the nodes of a binary tree four answers deep, or for the classes
/// of a length. Entry 0 is unused in a tree. One cache line.
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Row([Slot; 16]);
const NEW_ROW: Row = Row([FRESH; 16]);

/// Trust in each of the eight counters, `1 << 14` being one.
type Weights = [i16; 8];
/// A little under one in all: agreement says more than each counter alone.
const W_START: Weights = [2867; 8];
/// The same for five counters.
const W_FEW: Weights = [4096; 8];

/// The last correction: for each of 33 logits, 128 apart, what the answer
/// turned out to be.
type Curve = [u16; 33];
const STRAIGHT: Curve = {
    let mut t = [0; 33];
    let mut i = 0;
    while i < 33 {
        t[i] = SQUASH[if i < 32 { i * 128 } else { 4095 }];
        i += 1;
    }
    t
};

/// How far counters move: eight steps, `65536 >> shift` each.
type Rates = [u16; 8];
const fn rates(shifts: [(u32, u32); 4]) -> Rates {
    let mut t = [0; 8];
    let mut i = 0;
    while i < 4 {
        t[2 * i] = (1 << (16 - shifts[i].0)) as u16;
        t[2 * i + 1] = (1 << (16 - shifts[i].1)) as u16;
        i += 1;
    }
    t
}

/// Arithmetic on the eight counters behind an answer. Both versions give the
/// same results. SSE2 is part of x86-64, so none of this needs a check at run
/// time.
#[cfg(target_arch = "x86_64")]
mod lanes {
    use super::{Rates, STRETCH, Slot, Weights};
    use std::arch::x86_64::*;

    #[derive(Clone, Copy)]
    pub(super) struct Lanes(__m128i);

    #[inline(always)]
    pub(super) fn load(v: [Slot; 4]) -> Lanes {
        // SAFETY: SSE2; the load reads the 16 bytes of `v`.
        Lanes(unsafe { _mm_loadu_si128(v.as_ptr().cast()) })
    }

    /// The logits of the counters, or 0 for a slow one not in `USED`.
    #[inline(always)]
    pub(super) fn stretch<const USED: u32>(v: [Slot; 4]) -> Lanes {
        let lo = |v: u32| STRETCH[(v as u16 >> 4) as usize] as i32;
        let hi = |v: u32| STRETCH[(v >> 20) as usize] as i32;
        // SAFETY: SSE2; only values move.
        Lanes(unsafe {
            let mut x = _mm_cvtsi32_si128(lo(v[0]) & 0xFFFF);
            if USED & 2 != 0 {
                x = _mm_insert_epi16::<1>(x, hi(v[0]));
            }
            x = _mm_insert_epi16::<2>(x, lo(v[1]));
            if USED & 8 != 0 {
                x = _mm_insert_epi16::<3>(x, hi(v[1]));
            }
            x = _mm_insert_epi16::<4>(x, lo(v[2]));
            if USED & 32 != 0 {
                x = _mm_insert_epi16::<5>(x, hi(v[2]));
            }
            x = _mm_insert_epi16::<6>(x, lo(v[3]));
            if USED & 128 != 0 {
                x = _mm_insert_epi16::<7>(x, hi(v[3]));
            }
            x
        })
    }

    /// The logit that `x` and the weights add up to, in -2047..=2047.
    #[inline(always)]
    pub(super) fn dot(x: Lanes, w: &Weights) -> i32 {
        // SAFETY: SSE2; the load reads the 16 bytes of `w`.
        unsafe {
            let w = _mm_loadu_si128(w.as_ptr().cast());
            let s = _mm_madd_epi16(x.0, w);
            let s = _mm_add_epi32(s, _mm_shuffle_epi32::<0b0100_1110>(s));
            let s = _mm_add_epi32(s, _mm_shuffle_epi32::<0b1011_0001>(s));
            let s = _mm_srai_epi32::<14>(s);
            // The low half of the sum has it all: it is below 2^15.
            let s = _mm_min_epi16(s, _mm_set1_epi16(2047));
            _mm_extract_epi16::<0>(_mm_max_epi16(s, _mm_set1_epi16(-2047))) as i16 as i32
        }
    }

    /// Moves each weight by half of `x * err >> 15`, rounded.
    #[inline(always)]
    pub(super) fn train(w: &mut Weights, x: Lanes, err: i16) {
        // SAFETY: SSE2; the load and the store cover the 16 bytes of `w`.
        unsafe {
            let p = w.as_mut_ptr().cast::<__m128i>();
            let step = _mm_mulhi_epi16(_mm_add_epi16(x.0, x.0), _mm_set1_epi16(err));
            let step = _mm_srai_epi16::<1>(_mm_add_epi16(step, _mm_set1_epi16(1)));
            _mm_storeu_si128(p, _mm_adds_epi16(_mm_loadu_si128(p), step));
        }
    }

    /// Moves each counter towards the answer.
    #[inline(always)]
    pub(super) fn learn(v: Lanes, rates: &Rates, yes: bool) -> [Slot; 4] {
        let mut out = [0; 4];
        // SAFETY: SSE2; the load reads the 16 bytes of `rates` and the store
        // writes those of `out`.
        unsafe {
            let flip = _mm_set1_epi16(-(yes as i16));
            let t = _mm_xor_si128(v.0, flip);
            let r = _mm_loadu_si128(rates.as_ptr().cast());
            let t = _mm_xor_si128(_mm_sub_epi16(t, _mm_mulhi_epu16(t, r)), flip);
            _mm_storeu_si128(out.as_mut_ptr().cast(), t);
        }
        out
    }
}

#[cfg(any(test, not(target_arch = "x86_64")))]
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
mod plain {
    use super::{Rates, STRETCH, Slot, Weights};

    #[derive(Clone, Copy)]
    pub(super) struct Lanes([u16; 8]);

    #[inline(always)]
    pub(super) fn load(v: [Slot; 4]) -> Lanes {
        Lanes(std::array::from_fn(|i| (v[i / 2] >> (16 * (i % 2))) as u16))
    }

    #[inline(always)]
    pub(super) fn stretch<const USED: u32>(v: [Slot; 4]) -> Lanes {
        let mut x = load(v).0;
        for (i, x) in x.iter_mut().enumerate() {
            let used = i % 2 == 0 || USED >> i & 1 != 0;
            *x = if used {
                STRETCH[*x as usize >> 4] as u16
            } else {
                0
            };
        }
        Lanes(x)
    }

    #[inline(always)]
    pub(super) fn dot(x: Lanes, w: &Weights) -> i32 {
        let mut sum = 0;
        for (&x, &w) in x.0.iter().zip(w) {
            sum += x as i16 as i32 * w as i32;
        }
        (sum >> 14).clamp(-2047, 2047)
    }

    #[inline(always)]
    pub(super) fn train(w: &mut Weights, x: Lanes, err: i16) {
        for (w, x) in w.iter_mut().zip(x.0) {
            let step = ((2 * x as i16 as i32 * err as i32) >> 16) as i16;
            *w = w.saturating_add((step + 1) >> 1);
        }
    }

    #[inline(always)]
    pub(super) fn learn(v: Lanes, rates: &Rates, yes: bool) -> [Slot; 4] {
        let flip = (yes as u16).wrapping_neg();
        let mut t = v.0;
        for (t, &r) in t.iter_mut().zip(rates) {
            let u = *t ^ flip;
            *t = (u - ((u as u32 * r as u32) >> 16) as u16) ^ flip;
        }
        std::array::from_fn(|i| t[2 * i] as u32 | (t[2 * i + 1] as u32) << 16)
    }
}
#[cfg(not(target_arch = "x86_64"))]
use plain as lanes;

/// What all answers of one kind share.
struct Mixer<const SETS: usize> {
    w: [Weights; SETS],
    /// How many runs this stream has had.
    seen: u32,
}

impl<const SETS: usize> Mixer<SETS> {
    const fn new(w: Weights) -> Self {
        Mixer {
            w: [w; SETS],
            seen: 0,
        }
    }

    /// How much to learn from a mistake, in eighths: a lot at first, when the
    /// weights are far from right. Called once a run.
    #[inline(always)]
    fn pace(&mut self) -> i32 {
        self.seen = self.seen.saturating_add(1);
        if self.seen <= 1024 { 8 } else { 3 }
    }
}

/// Codes one answer from four slots and learns from it. `USED` says which slow
/// counters have a say: bit 1 for that of the first slot, then 3, 5 and 7.
#[inline(always)]
fn answer<C: Coder, const USED: u32>(
    c: &mut C,
    slots: [&mut Slot; 4],
    rates: &Rates,
    (w, pace): (&mut Weights, i32),
    curve: &mut Curve,
    want: bool,
) -> bool {
    let v = [*slots[0], *slots[1], *slots[2], *slots[3]];
    let x = lanes::stretch::<USED>(v);
    let at = (lanes::dot(x, w) + 2048) as usize;
    let mixed = SQUASH[at & 4095] as u32;
    // Between two points of the curve.
    let (i, part) = (at >> 7 & 31, at as i32 & 127);
    let (a, b) = (curve[i] as i32, curve[i + 1] as i32);
    let bent = (a + (((b - a) * part) >> 7)) as u32;
    // `mixed` keeps this off 0 and `TOTAL`.
    let p = (mixed + bent) >> 2;
    let near = &mut curve[i + (part >> 6) as usize];
    let yes = c.answer(p, want);

    // No branches on the answer: it is hard to guess, and while one stream
    // waits for it the decoder works on others.
    let goal = (yes as i32).wrapping_neg() & 65535;
    *near = (*near as i32 + ((goal - *near as i32) >> 6)) as u16;
    // The pace is at most 8, so this fits.
    let err = (((goal - mixed as i32) >> 1) * pace) >> 3;
    lanes::train(w, x, err as i16);
    let new = lanes::learn(lanes::load(v), rates, yes);
    for (s, v) in slots.into_iter().zip(new) {
        *s = v;
    }
    yes
}

// --- arithmetic coding -------------------------------------------------------

/// Probabilities given to the coder are out of this.
const TOTAL: u32 = 1 << 15;

/// One side of the coder. The encoder writes `want` and returns it; the
/// decoder ignores it and returns what it read.
trait Coder {
    const ENCODES: bool;
    /// One yes/no answer, with probability `p` of a yes, not 0 or `TOTAL`.
    fn answer(&mut self, p: u32, want: bool) -> bool;
    /// Called now and then. False means the output is too long.
    fn goes_on(&self) -> bool;
}

/// The coder is at a number in `low..low + range`. A yes is the lower part,
/// in proportion to its probability; neither part is ever empty. Once `range`
/// is below 2^32, both move up a word.
struct ArithEnc<'a> {
    /// What is not written yet; a carry goes to what is.
    low: u64,
    range: u64,
    dst: &'a mut Vec<u8>,
    /// What the length of `dst` must stay below.
    end: usize,
    /// Whether something did not fit.
    full: bool,
}

impl<'a> ArithEnc<'a> {
    fn new(dst: &'a mut Vec<u8>, end: usize) -> Self {
        ArithEnc {
            low: 0,
            range: u64::MAX,
            dst,
            end,
            full: false,
        }
    }

    /// Appends a word, if the output then is not too long.
    #[inline(always)]
    fn push(&mut self, word: u32) {
        if self.dst.len() + 4 < self.end {
            self.dst.extend_from_slice(&word.to_le_bytes());
        } else {
            self.full = true;
        }
    }

    /// Adds one to the number written so far. It never overflows: the whole
    /// of it stays below the end of the first range.
    #[cold]
    fn carry(&mut self) {
        // With words missing, that is no longer so.
        if self.full {
            return;
        }
        for word in self.dst.rchunks_exact_mut(4) {
            let w = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
            word.copy_from_slice(&w.wrapping_add(1).to_le_bytes());
            if w != u32::MAX {
                break;
            }
        }
    }

    /// Writes what is left. Returns false if the output is too long.
    fn finish(mut self) -> bool {
        // `range` is 2^32 or more, so a multiple of that is in it.
        let (up, over) = self.low.overflowing_add(u32::MAX as u64);
        if over {
            self.carry();
        }
        self.push((up >> 32) as u32);
        !self.full
    }
}

impl Coder for ArithEnc<'_> {
    const ENCODES: bool = true;

    #[inline(always)]
    fn answer(&mut self, p: u32, want: bool) -> bool {
        let part = (self.range >> 15) * p as u64;
        let no = (want as u64).wrapping_sub(1);
        let (low, over) = self.low.overflowing_add(part & no);
        if over {
            self.carry();
        }
        self.low = low;
        self.range = part & !no | (self.range - part) & no;
        if self.range >> 32 == 0 {
            self.push((self.low >> 32) as u32);
            self.low <<= 32;
            self.range <<= 32;
        }
        want
    }

    fn goes_on(&self) -> bool {
        !self.full
    }
}

struct ArithDec<'a> {
    /// How far the number is above the encoder's `low`.
    code: u64,
    range: u64,
    src: &'a [u8],
    p: usize,
}

impl<'a> ArithDec<'a> {
    fn new(src: &'a [u8]) -> Self {
        let mut d = ArithDec {
            code: 0,
            range: u64::MAX,
            src,
            p: 0,
        };
        d.word();
        d.word();
        d
    }

    /// Shifts in the next word. Past the end the coder reads zeros, which
    /// `finished` notices.
    #[inline(always)]
    fn word(&mut self) {
        let w = match self.src.get(self.p..self.p + 4) {
            Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            None => 0,
        };
        self.p += 4;
        self.code = self.code << 32 | w as u64;
    }

    /// Whether the coder has read what the encoder wrote, and no more: it is
    /// one word ahead.
    fn finished(&self) -> bool {
        self.p == self.src.len() + 4
    }
}

impl Coder for ArithDec<'_> {
    const ENCODES: bool = false;

    #[inline(always)]
    fn answer(&mut self, p: u32, _want: bool) -> bool {
        let part = (self.range >> 15) * p as u64;
        let (above, yes) = self.code.overflowing_sub(part);
        self.code = if yes { self.code } else { above };
        self.range = if yes { part } else { self.range - part };
        if self.range >> 32 == 0 {
            self.range <<= 32;
            self.word();
        }
        yes
    }

    fn goes_on(&self) -> bool {
        // A reader this far behind has been given a broken block.
        self.p <= self.src.len() + 4
    }
}

// --- model ---------------------------------------------------------------------

/// Run lengths: class `s` is a length of `LEN_BASE[s]` plus `LEN_BITS[s]`
/// plain bits. A longer run is cut. The cut keeps output in proportion to
/// input: even one endless run costs about two bytes per 32 KiB.
const LEN_BASE: [u32; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 15, 23, 39, 71, 135, 391];
const LEN_BITS: [u32; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 8, 15];
const MAX_RUN: usize = 391 + (1 << 15) - 1;
/// How many runs there are between two looks at the length of the output.
const CHECK: u32 = 1 << 12;

/// A byte takes 17 rows per context: one for its high half, then one for the
/// low half after each high half.
type Spell = [Row; 17];
const HASH_BITS: u32 = 9;
const PAIR_BITS: u32 = 10;
/// Counters for a byte: after the last byte, with no context, after a hash of
/// the last two, and by the byte two runs ago and the one before that.
const SPELL_RATES: Rates = rates([(4, 6), (2, 5), (3, 5), (4, 7)]);
/// For a byte, only the hash's slow counter is worth its time.
const SPELL_USED: u32 = 1 << 5;
const LEN_RATES: Rates = rates([(3, 6), (3, 6), (4, 7), (3, 6)]);
/// Which of two bytes still match, and how each goes on: 3 by 3 states.
const STATES: usize = 9;

/// The adaptive state both ends keep in step.
struct Model {
    /// A running average of each byte's length classes, scaled by two.
    hist: [u8; 256],
    byte_mix: Mixer<256>,                 // [node]
    after: Box<[Spell; 256]>,             // [last byte]
    pair: Box<[Spell; 1 << HASH_BITS]>,   // [hash of the last two bytes]
    any: Box<Spell>,                      // no context
    recent: [[Slot; 8]; STATES],          // [state][depth]
    byte_curve: Box<[[Curve; 2]; 256]>,   // [node][was the last run long?]
    len_mix: Mixer<16>,                   // [class]
    len_hist: Box<[Row; 32]>,             // [recent lengths of the byte]
    len_pair: Box<[Row; 1 << PAIR_BITS]>, // [hash of the byte and the one before]
    len_recent: Box<[Row; 8 * 256]>,      // [recent lengths, roughly][last two classes]
    len_byte: Box<[Row; 256 * 16]>,       // [byte][last class]
    len_curve: [Curve; 16],               // [class]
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
            hist: [0; 256],
            byte_mix: Mixer::new(W_FEW),
            after: boxed([NEW_ROW; 17]),
            pair: boxed([NEW_ROW; 17]),
            any: Box::new([NEW_ROW; 17]),
            recent: [[FRESH; 8]; STATES],
            byte_curve: boxed([STRAIGHT; 2]),
            len_mix: Mixer::new(W_START),
            len_hist: boxed(NEW_ROW),
            len_pair: boxed(NEW_ROW),
            len_recent: boxed(NEW_ROW),
            len_byte: boxed(NEW_ROW),
            len_curve: [STRAIGHT; 16],
        }
    }

    /// Returns to the starting state; allocates nothing.
    fn reset(&mut self) {
        self.hist = [0; 256];
        self.byte_mix = Mixer::new(W_FEW);
        self.after.fill([NEW_ROW; 17]);
        self.pair.fill([NEW_ROW; 17]);
        *self.any = [NEW_ROW; 17];
        self.recent = [[FRESH; 8]; STATES];
        self.byte_curve.fill([STRAIGHT; 2]);
        self.len_mix = Mixer::new(W_START);
        self.len_hist.fill(NEW_ROW);
        self.len_pair.fill(NEW_ROW);
        self.len_recent.fill(NEW_ROW);
        self.len_byte.fill(NEW_ROW);
        self.len_curve = [STRAIGHT; 16];
    }

    /// Codes a byte, high bit first.
    #[inline(always)]
    fn byte<C: Coder>(&mut self, coder: &mut C, ctx: &Place, want: usize) -> usize {
        let pace = self.byte_mix.pace();
        let after = &mut self.after[ctx.c1 & 255];
        let pair = &mut self.pair[hash::<HASH_BITS>(ctx.c1, ctx.c2)];
        // The bits so far, after a 1.
        let mut node = 1;
        for half in 0..2 {
            let row = half * (1 + (node & 15));
            let (a, b, c) = (&mut after[row], &mut self.any[row], &mut pair[row]);
            let mut at = 1;
            for d in 0..4 {
                let depth = 4 * half + d;
                // 0 if the byte is known to be another one, or 1 plus its next
                // bit.
                let match_state = |c: usize| {
                    let on = ((c | 256) >> (8 - depth) == node) as usize;
                    on * (1 + (c >> (7 - depth) & 1))
                };
                let state = 3 * match_state(ctx.c2) + match_state(ctx.c3);
                let yes = answer::<_, SPELL_USED>(
                    coder,
                    [
                        &mut a[at],
                        &mut b[at],
                        &mut c[at],
                        &mut self.recent[state][depth],
                    ],
                    &SPELL_RATES,
                    (&mut self.byte_mix.w[node & 255], pace),
                    &mut self.byte_curve[node & 255][(ctx.l1 > 1) as usize],
                    want >> (7 - depth) & 1 == 1,
                );
                at = at << 1 | yes as usize;
                node = node << 1 | yes as usize;
            }
        }
        node & 255
    }

    /// Codes the length of a run of the byte `c` after one of `c1`, where the
    /// last two lengths were of the classes `l1` and `l2`.
    #[inline(always)]
    fn length<C: Coder>(
        &mut self,
        coder: &mut C,
        [c, c1, l1, l2]: [usize; 4],
        want: u32,
    ) -> (usize, usize) {
        let h = self.hist[c & 255] as usize & 31;
        let (a, b) = (
            &mut self.len_hist[h],
            &mut self.len_pair[hash::<PAIR_BITS>(c, c1)],
        );
        let d = &mut self.len_recent[(h >> 2 << 8 | l1 << 4 | l2) & 2047];
        let e = &mut self.len_byte[(c << 4 | l1) & 4095];
        let class = LEN_BASE.partition_point(|&b| b <= want).wrapping_sub(1);
        let pace = self.len_mix.pace();
        let mut s = 0;
        while s < 15 {
            let slots = [&mut a.0[s], &mut b.0[s], &mut d.0[s], &mut e.0[s]];
            let mix = (&mut self.len_mix.w[s], pace);
            if answer::<_, 0xFF>(
                coder,
                slots,
                &LEN_RATES,
                mix,
                &mut self.len_curve[s],
                s == class,
            ) {
                break;
            }
            s += 1;
        }
        let mut more = 0;
        for i in (0..LEN_BITS[s]).rev() {
            let bit = want.wrapping_sub(LEN_BASE[s]) >> i & 1;
            more = more << 1 | coder.answer(TOTAL / 2, bit == 1) as u32;
        }
        self.hist[c & 255] = ((h * 3 + s * 2 + 2) >> 2).min(31) as u8;
        (s, (LEN_BASE[s] + more) as usize)
    }
}

impl std::ops::Index<usize> for Row {
    type Output = Slot;
    #[inline(always)]
    fn index(&self, i: usize) -> &Slot {
        &self.0[i & 15]
    }
}
impl std::ops::IndexMut<usize> for Row {
    #[inline(always)]
    fn index_mut(&mut self, i: usize) -> &mut Slot {
        &mut self.0[i & 15]
    }
}

/// The length of the run at the start of `b`, at most `MAX_RUN`.
fn run_length(b: &[u8]) -> usize {
    let c = b[0];
    let b = &b[..b.len().min(MAX_RUN)];
    b.iter().position(|&x| x != c).unwrap_or(b.len())
}

/// What the coder knows of the runs before the next one.
struct Place {
    /// The bytes of the last two runs, and the most recent other one.
    c1: usize,
    c2: usize,
    c3: usize,
    /// The classes of the last two lengths.
    l1: usize,
    l2: usize,
}

/// Codes `buf`. The encoder reads it; the decoder writes it. Both follow the
/// same path through the model. Returns false if the input is broken, or the
/// output too long.
fn code<C: Coder>(m: &mut Model, coder: &mut C, buf: &mut [u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    if crate::cpu::fast_x86() {
        // SAFETY: the CPU has all that `code_v3` is compiled for.
        return unsafe { code_v3(m, coder, buf) };
    }
    code_any(m, coder, buf)
}

/// The same code, compiled for CPUs with shorter forms of these instructions.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2")]
unsafe fn code_v3<C: Coder>(m: &mut Model, coder: &mut C, buf: &mut [u8]) -> bool {
    code_any(m, coder, buf)
}

#[inline(always)]
fn code_any<C: Coder>(m: &mut Model, coder: &mut C, buf: &mut [u8]) -> bool {
    m.reset();
    let mut p = Place {
        c1: 0,
        c2: 1,
        c3: 2,
        l1: 0,
        l2: 0,
    };
    let n = buf.len();
    let (mut i, mut left) = (0, CHECK);
    while i < n {
        left -= 1;
        if left == 0 {
            if !coder.goes_on() {
                return false;
            }
            left = CHECK;
        }
        let want = if C::ENCODES { buf[i] as usize } else { 0 };
        let c = m.byte(coder, &p, want);
        let run = if C::ENCODES { run_length(&buf[i..]) } else { 1 } as u32;
        let (class, len) = m.length(coder, [c, p.c1, p.l1, p.l2], run);
        (p.l2, p.l1) = (p.l1, class);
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
        // Only a cut run is followed by one of the same byte.
        if c != p.c1 {
            if c != p.c2 {
                p.c3 = p.c2;
            }
            (p.c2, p.c1) = (p.c1, c);
        }
    }
    coder.goes_on()
}

// --- block engine --------------------------------------------------------------

/// Compresses blocks with the transform and the coder above.
pub(crate) struct Encoder {
    model: Model,
    lzp: lzp::Lzp,
    /// The block without its long repeats.
    text: Vec<u8>,
    fwd: bwt::Forward,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            model: Model::new(),
            lzp: lzp::Lzp::default(),
            text: Vec::new(),
            fwd: bwt::Forward::default(),
        }
    }

    /// Puts `bytes` away in the memory of the sort, until the next block.
    pub(crate) fn keep(&mut self, bytes: &[u8]) {
        self.fwd.bytes(bytes.len()).copy_from_slice(bytes);
    }

    /// The `n` bytes that [`keep`](Self::keep) has put away.
    pub(crate) fn kept(&mut self, n: usize) -> &[u8] {
        self.fwd.bytes(n)
    }

    /// Appends the coded block for `src` to `dst`. Returns false, leaving
    /// `dst` as it was, if the block would take `max` bytes or more.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, src: &[u8], max: usize) -> bool {
        if src.is_empty() || src.len() > bwt::MAX_BLOCK {
            return false;
        }
        let at = dst.len();
        let mut text = std::mem::take(&mut self.text);
        text.resize(src.len(), 0);
        let mut fits = false;
        if let Some((n, min)) = self.lzp.encode(src, &mut text) {
            fits = self.sorted(dst, &text[..n], min, at.saturating_add(max));
            // The decoder takes no block that is smaller than this.
            fits &= dst.len() - at > src.len() / 32768;
        }
        self.text = text;
        if !fits {
            dst.truncate(at);
            fits = self.sorted(dst, src, 0, at.saturating_add(max));
        }
        if !fits {
            dst.truncate(at);
        }
        fits
    }

    /// Appends a u32 with the length of `text` in its low 24 bits and the
    /// shortest repeat that was taken out of it in the others, 0 for none;
    /// the u32 row of each of its pieces; and its coded transform. Returns
    /// false if `dst` would be `end` bytes long or longer.
    fn sorted(&mut self, dst: &mut Vec<u8>, text: &[u8], min: usize, end: usize) -> bool {
        let mut rows = [0u32; 8];
        let rows = &mut rows[..bwt::pieces(text.len()).0];
        let bwt = self.fwd.run(text, rows);
        if dst.len() + 4 * (1 + rows.len()) >= end {
            return false;
        }
        dst.extend_from_slice(&((min << 24 | text.len()) as u32).to_le_bytes());
        for r in rows.iter() {
            dst.extend_from_slice(&r.to_le_bytes());
        }
        let mut c = ArithEnc::new(dst, end);
        code(&mut self.model, &mut c, bwt) && c.finish()
    }
}

/// Expands blocks made by [`Encoder`].
pub(crate) struct Decoder {
    model: Model,
    bwt: Vec<u8>,
    inv: bwt::Inverse,
    /// The block without its long repeats.
    text: Vec<u8>,
    lzp: lzp::Lzp,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Decoder {
            model: Model::new(),
            bwt: Vec::new(),
            inv: bwt::Inverse::default(),
            text: Vec::new(),
            lzp: lzp::Lzp::default(),
        }
    }

    /// Decodes the block `src` into `out`, which must be the block's raw
    /// length. Returns false if the block is malformed.
    pub(crate) fn decode(&mut self, out: &mut [u8], src: &[u8]) -> bool {
        if out.is_empty() || out.len() > bwt::MAX_BLOCK {
            return false;
        }
        // The longest run costs 15 bits and more, and the encoder sees to it
        // that a real block is never this small for its output. Refusing early
        // keeps a few forged bytes from buying a whole block of memory and
        // work.
        if out.len() / 32768 > src.len() {
            return false;
        }
        let Some((n, src)) = src.split_first_chunk() else {
            return false;
        };
        let n = u32::from_le_bytes(*n) as usize;
        let (n, min) = (n & 0xFF_FFFF, n >> 24);
        let k = bwt::pieces(n).0;
        if n == 0 || n > out.len() || src.len() < 4 * k {
            return false;
        }
        let mut rows = [0u32; 8];
        for (r, b) in rows.iter_mut().zip(src[..4 * k].as_chunks().0) {
            *r = u32::from_le_bytes(*b);
        }
        self.bwt.resize(n, 0);
        let mut c = ArithDec::new(&src[4 * k..]);
        if !(code(&mut self.model, &mut c, &mut self.bwt) && c.finished()) {
            return false;
        }
        if min == 0 {
            return n == out.len() && self.inv.run(&self.bwt, &rows[..k], out);
        }
        self.text.resize(n, 0);
        self.inv.run(&self.bwt, &rows[..k], &mut self.text) && self.lzp.decode(&self.text, min, out)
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
            let v = 65536.0 / (1.0 + (-(i as f64 - 2048.0) / 256.0).exp());
            assert_eq!(SQUASH[i], v.clamp(16.0, 65520.0) as u16, "{i}");
        }
    }

    #[test]
    fn length_symbols_cover_every_length() {
        for s in 0..15 {
            assert_eq!(LEN_BASE[s] + (1 << LEN_BITS[s]), LEN_BASE[s + 1]);
        }
        assert_eq!(LEN_BASE[15] as usize + (1 << LEN_BITS[15]) - 1, MAX_RUN);
    }

    /// The two versions of the arithmetic agree on any numbers.
    #[test]
    fn plain_lanes_agree() {
        let mut r = Rng::new(33);
        let edge = |r: &mut Rng| match r.below(4) {
            0 => 0,
            1 => u32::MAX,
            _ => r.next() as u32,
        };
        for _ in 0..100_000 {
            let v: [Slot; 4] = std::array::from_fn(|_| edge(&mut r));
            let mut w: Weights = std::array::from_fn(|_| edge(&mut r) as i16);
            let mut u = w;
            let (x, y) = (lanes::stretch::<0x7F>(v), plain::stretch::<0x7F>(v));
            // Opposite extremes in two neighbours would overflow an i32 in one
            // place only if a logit could be -32768.
            assert_eq!(lanes::dot(x, &w), plain::dot(y, &w));
            let err = edge(&mut r) as i16;
            lanes::train(&mut w, x, err);
            plain::train(&mut u, y, err);
            assert_eq!(w, u);
            for rates in [&SPELL_RATES, &LEN_RATES] {
                for yes in [false, true] {
                    let a = lanes::learn(lanes::load(v), rates, yes);
                    assert_eq!(a, plain::learn(plain::load(v), rates, yes));
                }
            }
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
        for i in 0..60 {
            let mut s = Vec::new();
            let n = r.below(if i % 20 == 0 { 300_000 } else { 20_000 }) as usize;
            while s.len() < n {
                let log = if r.below(50) == 0 { 18 } else { 5 };
                let max = 1 << r.below(log);
                s.resize(s.len() + 1 + r.below(max) as usize, r.next() as u8);
            }
            let mut dst = Vec::new();
            let mut c = ArithEnc::new(&mut dst, usize::MAX);
            assert!(code(&mut m, &mut c, &mut s) && c.finish());
            let mut out = vec![0; s.len()];
            let mut c = ArithDec::new(&dst);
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
