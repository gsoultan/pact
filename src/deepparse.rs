//! Parsing for level 9; see `deep` for the format.
//!
//! As in `optimal`, the cheapest way to write the text up to each position
//! follows from the cheapest ways to earlier ones. Two things differ. Prices
//! depend on what comes before, because the coder's do. And a few ways to each
//! position are kept, each with another last offset: one that is dearer so far
//! may leave behind just the offset that is needed next.
//!
//! The block is parsed a part at a time, and each part twice. The first time
//! only the best way to a position is kept, and prices come from the parts
//! before. It shows what this part is like, which makes better prices for the
//! second time.

use crate::deep::*;
use crate::lz;
use crate::optimal::log2;
use crate::parse::Bytes;
use crate::suffix::{Finder, MAX_LEN, Match};
use std::hint::select_unpredictable as pick;

/// A match of `len` bytes at `pos` from `off` bytes back. The literals before
/// it start where the last one ends.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Seq {
    pub(crate) pos: u32,
    pub(crate) len: u32,
    pub(crate) off: u32,
}

/// Positions searched for matches of every length. Before those, only the last
/// place with the same few bytes is known.
const WINDOW: usize = (24 << 20) >> (2 * lz::SMALLER);
/// How much text is parsed at a time. No match goes past the end of its part.
pub(crate) const PART: usize = 1 << (17 - lz::SMALLER);
/// Ways to a position that are kept the second time.
const WAYS: usize = 4;
/// Shortest match with a new offset.
const MIN_NEW: usize = 3;
/// Lengths up to this are weighed one by one. Of longer matches only the whole
/// and up to [`SHORTER`] bytes less are.
const LONGEST: usize = MAX_LEN as usize;
const SHORTER: usize = 8;
const LENS: usize = LONGEST + 1;
/// Lengths weighed at once.
const STEP: usize = 8;
/// Matches from this length on are taken without weighing alternatives.
const NICE: usize = 273;
/// Inside a match from this length on, only what leads further is weighed, but
/// all of it again in the last few bytes.
const RIDE: usize = 32;
const RIDE_END: usize = 8;
/// How many positions with the same [`MAX_LEN`] bytes are compared to find the
/// longest match.
const OLDER: usize = 4;
/// Matches in a part. It ends early if there are more.
const MATCHES: usize = PART * 8 + LENS;

// What some things cost extra, in 1/256 of a bit. The first few are for the
// time that the decoder takes: what saves next to nothing is not worth it.
const LITERAL: u32 = 128;
const SEQUENCE: u32 = 256;
const NEW_OFFSET: u32 = 32;
/// Prices that come from a parse with many short matches make those cheap and
/// the literals they stand for dear, so the next parse has many too. In the
/// first pass over a part, new offsets cost this much more, which ends that.
const WARY: i32 = 2048;

/// A position is passed over if a match goes by for at most this much more than
/// it took to get there, and nothing leads further from there. In the first
/// pass and in the second.
const SLACK: [i32; 2] = [1536, 256];

/// What follows from a way to a position.
#[derive(Clone, Copy, Default)]
#[repr(align(16))]
struct State {
    /// The recent offsets.
    reps: [u32; 3],
    /// The last command, and above it how many literals there were since.
    tag: u32,
}

impl State {
    fn new(reps: [u32; 3], run: u32, cmd: u8) -> Self {
        State {
            reps,
            tag: run << 8 | cmd as u32,
        }
    }
    #[inline(always)]
    fn cmd(self) -> u8 {
        self.tag as u8
    }
    #[inline(always)]
    fn run(self) -> u32 {
        self.tag >> 8
    }
    /// The row of the prices of a command that comes next, if its offset is of
    /// this kind.
    #[inline(always)]
    fn row(self, kind: u32) -> usize {
        ((self.tag & 255) << 4 | kind << 2 | self.run().min(lz::LL_MORE)) as usize
    }
}

/// States of this many positions are kept, more than a match that does not end
/// the search is long.
const RING: usize = 512;
const _: () = assert!(RING > NICE);

/// Costs start far below zero, to have room for a whole part. They can go
/// down, too: one more literal can make the length of a run cheaper to write.
const FREE: i32 = (-1 << 29) + (1 << 14);
/// Half a byte costs at most this, just below 8 bits. So a part full of
/// literals, which also have the length of their run to pay for, never costs
/// more than there is room for.
const DEAREST: i32 = 3966;
const _: () = assert!(FREE + PART as i32 * (DEAREST + LITERAL as i32) < -(1 << 14));
/// The key of a way that is not there: more than all others.
const NONE: i32 = -1;

/// Lists by position have room for matches that go past the part. They are
/// apart by a little more, so that places in different lists that are used
/// together do not look alike to the CPU.
const LIST: usize = PART + 144;
const _: () = assert!(LIST >= PART + LENS + 2 * STEP);

/// The ways to each position of the part, cheapest first, each with another
/// last offset.
///
/// A way is a key and a step. The key is four times what it costs, plus which
/// of the ways to where the step starts it goes on from. The step is a
/// [`Match`]. A literal has length 1 and the last offset. Length 0 means that
/// the offset is a place in `far`.
///
/// Nothing may make a reference to these while [`Parser::parse`] has pointers
/// to them.
struct Path {
    /// A list of keys for each of the ways, then as many lists of steps.
    slots: Vec<i32>,
    /// Length and offset of matches longer than [`LONGEST`]. There are as many
    /// places for each position they end at as it has ways.
    far: Vec<[u32; 2]>,
    /// Where the ways to the last [`RING`] positions have led.
    states: Vec<[State; WAYS]>,
}

/// Work on eight numbers at once, which has a version for newer CPUs.
///
/// # Safety
/// For all of these, the CPU must have the features of the kernel, and
/// pointers be good for eight items.
pub(crate) trait Kernel {
    type V: Copy;
    unsafe fn load(p: *const i32) -> Self::V;
    unsafe fn store(p: *mut i32, v: Self::V);
    /// Eight prices.
    unsafe fn widen(p: *const u16) -> Self::V;
    unsafe fn all(x: i32) -> Self::V;
    /// Adds 0, 1, 2 and so on.
    unsafe fn count(v: Self::V) -> Self::V;
    unsafe fn add(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn or(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn shl<const N: i32>(a: Self::V) -> Self::V;
    unsafe fn shr<const N: i32>(a: Self::V) -> Self::V;
    unsafe fn min(a: Self::V, b: Self::V) -> Self::V;
    unsafe fn max(a: Self::V, b: Self::V) -> Self::V;
    /// All bits set where `a > b`, else none.
    unsafe fn gt(a: Self::V, b: Self::V) -> Self::V;
    /// The same where the steps `a` and `b` have the same offset.
    unsafe fn alike(a: Self::V, b: Self::V) -> Self::V;
    /// `a` where `on` has all bits set, `b` where none.
    unsafe fn pick(on: Self::V, a: Self::V, b: Self::V) -> Self::V;
    /// `v` with `x` as the first number.
    unsafe fn first(v: Self::V, x: i32) -> Self::V;
    /// [`offer`] compiled for the CPU.
    unsafe fn offer<const W: usize>(
        at: *mut i32,
        prices: *const u16,
        key: i32,
        off: u32,
        from: usize,
        len: usize,
    );
    /// [`Parser::parse`] compiled for the CPU.
    unsafe fn parse<const W: usize>(parser: &mut Parser, part: &Part);
}

/// How many bits of a [`Match`] are its length, and how many its offset.
const LEN_BITS: i32 = MAX_LEN.count_ones() as i32;
const OFF_BITS: i32 = 32 - LEN_BITS;

/// Kernel for any CPU.
pub(crate) struct Plain;

#[inline(always)]
fn each(f: impl Fn(usize) -> i32) -> [i32; STEP] {
    let mut v = [0; STEP];
    for (i, v) in v.iter_mut().enumerate() {
        *v = f(i);
    }
    v
}

// SAFETY, for all of these: the caller vouches for the pointers.
#[allow(clippy::undocumented_unsafe_blocks)]
impl Kernel for Plain {
    type V = [i32; STEP];
    #[inline(always)]
    unsafe fn load(p: *const i32) -> Self::V {
        unsafe { p.cast::<Self::V>().read_unaligned() }
    }
    #[inline(always)]
    unsafe fn store(p: *mut i32, v: Self::V) {
        unsafe { p.cast::<Self::V>().write_unaligned(v) }
    }
    #[inline(always)]
    unsafe fn widen(p: *const u16) -> Self::V {
        let v = unsafe { p.cast::<[u16; STEP]>().read_unaligned() };
        each(|i| v[i] as i32)
    }
    #[inline(always)]
    unsafe fn all(x: i32) -> Self::V {
        [x; STEP]
    }
    #[inline(always)]
    unsafe fn count(v: Self::V) -> Self::V {
        each(|i| v[i] + i as i32)
    }
    #[inline(always)]
    unsafe fn add(a: Self::V, b: Self::V) -> Self::V {
        each(|i| a[i].wrapping_add(b[i]))
    }
    #[inline(always)]
    unsafe fn or(a: Self::V, b: Self::V) -> Self::V {
        each(|i| a[i] | b[i])
    }
    #[inline(always)]
    unsafe fn shl<const N: i32>(a: Self::V) -> Self::V {
        each(|i| a[i] << N)
    }
    #[inline(always)]
    unsafe fn shr<const N: i32>(a: Self::V) -> Self::V {
        each(|i| (a[i] as u32 >> N) as i32)
    }
    #[inline(always)]
    unsafe fn min(a: Self::V, b: Self::V) -> Self::V {
        each(|i| a[i].min(b[i]))
    }
    #[inline(always)]
    unsafe fn max(a: Self::V, b: Self::V) -> Self::V {
        each(|i| a[i].max(b[i]))
    }
    #[inline(always)]
    unsafe fn gt(a: Self::V, b: Self::V) -> Self::V {
        each(|i| -((a[i] > b[i]) as i32))
    }
    #[inline(always)]
    unsafe fn alike(a: Self::V, b: Self::V) -> Self::V {
        each(|i| -(((a[i] ^ b[i]) << LEN_BITS == 0) as i32))
    }
    #[inline(always)]
    unsafe fn pick(on: Self::V, a: Self::V, b: Self::V) -> Self::V {
        each(|i| on[i] & a[i] | !on[i] & b[i])
    }
    #[inline(always)]
    unsafe fn first(mut v: Self::V, x: i32) -> Self::V {
        v[0] = x;
        v
    }
    unsafe fn offer<const W: usize>(
        at: *mut i32,
        prices: *const u16,
        key: i32,
        off: u32,
        from: usize,
        len: usize,
    ) {
        unsafe { offer::<Plain, W>(at, prices, key, off, from, len) }
    }
    unsafe fn parse<const W: usize>(parser: &mut Parser, part: &Part) {
        unsafe { parser.parse::<Plain, W>(part) }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    /// Kernel for x86-64-v3.
    pub(crate) struct V3;

    // SAFETY, for all of these: the caller vouches for the CPU and the
    // pointers.
    #[allow(clippy::undocumented_unsafe_blocks)]
    impl Kernel for V3 {
        type V = __m256i;
        #[inline(always)]
        unsafe fn load(p: *const i32) -> __m256i {
            unsafe { _mm256_loadu_si256(p.cast()) }
        }
        #[inline(always)]
        unsafe fn store(p: *mut i32, v: __m256i) {
            unsafe { _mm256_storeu_si256(p.cast(), v) }
        }
        #[inline(always)]
        unsafe fn widen(p: *const u16) -> __m256i {
            unsafe { _mm256_cvtepu16_epi32(_mm_loadu_si128(p.cast())) }
        }
        #[inline(always)]
        unsafe fn all(x: i32) -> __m256i {
            unsafe { _mm256_set1_epi32(x) }
        }
        #[inline(always)]
        unsafe fn count(v: __m256i) -> __m256i {
            unsafe { _mm256_add_epi32(v, _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7)) }
        }
        #[inline(always)]
        unsafe fn add(a: __m256i, b: __m256i) -> __m256i {
            unsafe { _mm256_add_epi32(a, b) }
        }
        #[inline(always)]
        unsafe fn or(a: __m256i, b: __m256i) -> __m256i {
            unsafe { _mm256_or_si256(a, b) }
        }
        #[inline(always)]
        unsafe fn shl<const N: i32>(a: __m256i) -> __m256i {
            unsafe { _mm256_slli_epi32::<N>(a) }
        }
        #[inline(always)]
        unsafe fn shr<const N: i32>(a: __m256i) -> __m256i {
            unsafe { _mm256_srli_epi32::<N>(a) }
        }
        #[inline(always)]
        unsafe fn min(a: __m256i, b: __m256i) -> __m256i {
            unsafe { _mm256_min_epi32(a, b) }
        }
        #[inline(always)]
        unsafe fn max(a: __m256i, b: __m256i) -> __m256i {
            unsafe { _mm256_max_epi32(a, b) }
        }
        #[inline(always)]
        unsafe fn gt(a: __m256i, b: __m256i) -> __m256i {
            unsafe { _mm256_cmpgt_epi32(a, b) }
        }
        #[inline(always)]
        unsafe fn alike(a: __m256i, b: __m256i) -> __m256i {
            unsafe {
                let other = _mm256_slli_epi32::<LEN_BITS>(_mm256_xor_si256(a, b));
                _mm256_cmpeq_epi32(other, _mm256_setzero_si256())
            }
        }
        #[inline(always)]
        unsafe fn pick(on: __m256i, a: __m256i, b: __m256i) -> __m256i {
            unsafe { _mm256_blendv_epi8(b, a, on) }
        }
        #[inline(always)]
        unsafe fn first(v: __m256i, x: i32) -> __m256i {
            unsafe { _mm256_blend_epi32::<1>(v, _mm256_castsi128_si256(_mm_cvtsi32_si128(x))) }
        }
        #[inline(always)]
        unsafe fn offer<const W: usize>(
            at: *mut i32,
            prices: *const u16,
            key: i32,
            off: u32,
            from: usize,
            len: usize,
        ) {
            #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
            #[inline(never)]
            unsafe fn compiled<const W: usize>(
                at: *mut i32,
                prices: *const u16,
                key: i32,
                off: u32,
                from: usize,
                len: usize,
            ) {
                unsafe { offer::<V3, W>(at, prices, key, off, from, len) }
            }
            unsafe { compiled::<W>(at, prices, key, off, from, len) }
        }
        #[inline(always)]
        unsafe fn parse<const W: usize>(parser: &mut Parser, part: &Part) {
            #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
            #[inline(never)]
            unsafe fn compiled<const W: usize>(parser: &mut Parser, part: &Part) {
                unsafe { parser.parse::<V3, W>(part) }
            }
            unsafe { compiled::<W>(parser, part) }
        }
    }
}

// --- prices ----------------------------------------------------------------

/// Counts and probabilities have the literals' rows first, in the order of
/// the coder's, then these. Commands, lengths and offsets are priced from a
/// little less than the coder knows.
const LITS: usize = ROWS - LIT_HI[0];
/// By the last command, and by its high half.
const C_HI: [usize; 2] = [LITS, LITS + 256];
/// By the high half and the last command, and by the high half alone.
const C_LO: [usize; 2] = [LITS + 272, LITS + 272 + 4096];
/// Length bytes by kind, and by kind and high half.
const L_HI: usize = C_LO[1] + 16;
const L_LO: usize = L_HI + 2;
/// Offset symbols by the class of the match length, by that and the high half,
/// and by the high half alone.
const O_HI: usize = L_LO + 32;
const O_LO: [usize; 2] = [O_HI + 8, O_HI + 8 + 128];
const TABLES: usize = O_LO[1] + 16;

/// How often each half came.
type Tally = [u16; 16];

/// What a symbol adds to its counts, so that these can fade slowly.
const ONE: u16 = 16;
/// Counts are halved from here on. What is left of the parts before is at most
/// three times as much, so the sum of both fits.
const MOST: u16 = 16000;
/// How much of its counts a part leaves to the next, out of 64.
const LEFT: u32 = 48;

struct Stats {
    now: Vec<Tally>,
    /// From the parts before, fading.
    old: Vec<Tally>,
}

impl Stats {
    fn new() -> Self {
        Stats {
            now: vec![[0; 16]; TABLES],
            old: vec![[0; 16]; TABLES],
        }
    }

    #[inline(always)]
    fn add(&mut self, r: usize, s: usize) {
        let row = &mut self.now[r];
        row[s & 15] += ONE;
        if row[s & 15] >= MOST {
            for c in row {
                *c /= 2;
            }
        }
    }

    #[inline(always)]
    fn literal(&mut self, near: u8, like: u8, first: bool, b: u8) {
        let (high, low) = (b as usize >> 4, b as usize & 15);
        for r in literal_high(near, like, first) {
            self.add(r - LIT_HI[0], high);
        }
        for r in literal_low(like, first, high) {
            self.add(r - LIT_HI[0], low);
        }
    }

    #[inline(always)]
    fn command(&mut self, last: u8, c: u8) {
        let (last, high, low) = (last as usize, c as usize >> 4, c as usize & 15);
        self.add(C_HI[0] + last, high);
        self.add(C_HI[1] + (last >> 4), high);
        self.add(C_LO[0] + (high << 8) + last, low);
        self.add(C_LO[1] + high, low);
    }

    #[inline(always)]
    fn length(&mut self, kind: usize, v: u32) {
        let b = match v {
            ..lz::LONG => v as usize,
            _ => lz::split_long(v).0 as usize,
        };
        self.add(L_HI + kind, b >> 4);
        self.add(L_LO + (kind << 4) + (b >> 4), b & 15);
    }

    #[inline(always)]
    fn offset(&mut self, class: usize, sym: u8) {
        let (high, low) = (sym as usize >> 4, sym as usize & 15);
        self.add(O_HI + class, high);
        self.add(O_LO[0] + (class << 4) + high, low);
        self.add(O_LO[1] + high, low);
    }

    /// Counts to start a block from: `s` is its first part.
    fn guess(&mut self, s: &[u8]) {
        self.now.fill([0; 16]);
        self.old.fill([0; 16]);
        let mut h = [[1u32; 16]; 16];
        for &b in s {
            h[b as usize >> 4][b as usize & 15] += 1;
        }
        // Each row starts with a few literals' worth of these.
        let share = |c: &[u32; 16]| -> Tally {
            let sum: u32 = c.iter().sum();
            c.map(|c| (c as u64 * (4 * ONE) as u64 / sum as u64) as u16)
        };
        let high = share(&h.map(|r| r.iter().sum()));
        let low = h.map(|r| share(&r));
        let (a, b) = self.old[..LITS].split_at_mut(LIT_LO[0] - LIT_HI[0]);
        a.fill(high);
        for (r, c) in b.iter_mut().enumerate() {
            *c = low[r & 15];
        }
        // The rest starts like the coder's rows, and with more: it is less
        // likely to be wrong.
        let share = |s: &Shares| -> Tally {
            let s = s.map(|s| SHARES[s as usize & 15] as u32);
            let sum: u32 = s.iter().sum();
            s.map(|s| (s * 32 * ONE as u32 / sum) as u16)
        };
        let [cmds, runs, lens, offs] = TYPICAL.each_ref().map(|t| t.map(|s| share(&s)));
        self.old[C_HI[0]..C_LO[0]].fill(cmds[0]);
        self.old[L_HI..L_LO].copy_from_slice(&[runs[0], lens[0]]);
        self.old[O_HI..O_LO[0]].fill(offs[0]);
        for h in 0..16 {
            self.old[C_LO[0] + (h << 8)..][..256].fill(cmds[1 + h]);
            self.old[C_LO[1] + h] = cmds[1 + h];
            self.old[L_LO + h] = runs[1 + h];
            self.old[L_LO + 16 + h] = lens[1 + h];
            for class in 0..8 {
                self.old[O_LO[0] + (class << 4) + h] = offs[1 + h];
            }
            self.old[O_LO[1] + h] = offs[1 + h];
        }
    }
}

/// Prices are in 1/256 of a bit. All that the inner loop looks up is in one
/// list, so that one pointer finds it. First there is how likely each symbol
/// is by row, out of 2^15, then these.
///
/// Prices by [`State::row`], then by length: a command and any length byte for
/// the match. Length 0 has the round in which the row was worked out: most
/// rows are not used in most rounds.
const SEQS: usize = TABLES * 16;
/// By offset symbol and length, with the extra bits. There is a row to spare
/// because eight prices are read at once.
const OFFS: usize = SEQS + 4096 * LENS;
/// What the literal after so many others adds to the length of its run.
const STEPS: usize = OFFS + (SYMS + 1) * LENS;
/// By how likely something is, out of 2^12.
const BITS: usize = STEPS + 512;
const LISTED: usize = BITS + 4096;

/// Offset symbols in use.
const SYMS: usize = 192;

#[derive(Clone, Copy)]
#[repr(align(64))]
struct Line([u16; 32]);

struct Prices {
    /// Nothing may make a reference to write to this while [`Parser::parse`]
    /// has a pointer to it.
    list: Vec<Line>,
    lens: [[u16; 256]; 2],
    round: u16,
}

impl Prices {
    fn new() -> Self {
        let mut p = Prices {
            list: vec![Line([0; 32]); LISTED.div_ceil(32)],
            lens: [[0; 256]; 2],
            round: 0,
        };
        for i in 0..4096 {
            // A quarter more than `i`, as that was rounded down.
            let bits = (14 << 8) - log2(4 * i.max(1) + 1);
            p.all()[BITS + i as usize] = bits as u16;
        }
        p
    }

    #[inline(always)]
    fn at(&mut self) -> *mut u16 {
        self.list.as_mut_ptr().cast()
    }

    #[inline(always)]
    fn all(&mut self) -> &mut [u16] {
        // SAFETY: a line is 32 numbers and nothing else.
        unsafe {
            std::slice::from_raw_parts_mut(self.list.as_mut_ptr().cast(), self.list.len() * 32)
        }
    }

    #[inline(always)]
    fn get(&self, i: usize) -> u32 {
        self.list[i / 32].0[i % 32] as u32
    }

    /// How likely symbol `s` is in row `r`.
    #[inline(always)]
    fn odds(&self, r: usize, s: usize) -> u32 {
        self.get(r * 16 + s)
    }

    /// The price of something this likely, out of 2^15.
    #[inline(always)]
    fn bits(&self, odds: u32) -> u32 {
        self.get(BITS + (odds as usize >> 3))
    }

    /// Works out how likely the symbols of a row are.
    #[inline(always)]
    fn row(&mut self, r: usize, c: &Tally) {
        let sum: u32 = c.iter().map(|&c| c as u32 + ONE as u32).sum();
        // Make the sum a number of 16 bits, and with it the counts.
        let up = sum.leading_zeros().saturating_sub(16);
        let down = 16u32.saturating_sub(sum.leading_zeros());
        let scale = (32767u32 << 16) / (sum << up >> down).max(1);
        let scale = scale.min(65535) as u16;
        let out = &mut self.all()[r * 16..][..16];
        for (p, &c) in out.iter_mut().zip(c) {
            let c = (c + ONE) << up >> down;
            *p = ((c as u32 * scale as u32) >> 16) as u16;
        }
    }

    /// Sets the prices to what the counts of the part and before imply. Rows
    /// that were not used since the last time stay as they are, unless `all`.
    #[inline(always)]
    fn update(&mut self, c: &Stats, all: bool) {
        for (r, (a, b)) in c.now.iter().zip(&c.old).enumerate() {
            if all || *a != [0; 16] {
                self.row(r, &std::array::from_fn(|i| a[i] + b[i]));
            }
        }
        self.derive();
    }

    /// Makes the counts of this part old ones and does the same.
    #[inline(always)]
    fn fade(&mut self, c: &mut Stats) {
        for (r, (a, b)) in c.now.iter_mut().zip(&mut c.old).enumerate() {
            if *a != [0; 16] {
                for (a, b) in a.iter_mut().zip(&mut *b) {
                    *b = ((*b as u32 + *a as u32) * LEFT / 64) as u16;
                    *a = 0;
                }
                self.row(r, b);
            }
        }
        self.derive();
    }

    /// Works out the rest from how likely symbols are.
    #[inline(always)]
    fn derive(&mut self) {
        for kind in 0..2 {
            for v in 0..256 {
                let high = self.odds(L_HI + kind, v >> 4);
                let low = self.odds(L_LO + (kind << 4) + (v >> 4), v & 15);
                self.lens[kind][v] = (self.bits(high) + self.bits(low)) as u16;
            }
        }
        let mut before = 0;
        for run in 0..511 {
            let next = match run + 1 {
                ..lz::LL_MORE => 0,
                run => self.length(0, run - lz::LL_MORE),
            };
            self.all()[STEPS + run as usize] = (next as i32 - before as i32) as u16;
            before = next;
        }
        self.round = self.round.wrapping_add(1);
        if self.round == 0 {
            // None may look worked out because its round comes again.
            for r in 0..4096 {
                self.all()[SEQS + r * LENS] = 0;
            }
            self.round = 1;
        }
        for sym in 0..SYMS {
            let (high, low) = (sym >> 4, sym & 15);
            let by_class: [u16; 8] = std::array::from_fn(|class| {
                let h = self.odds(O_HI + class, high);
                let l =
                    self.odds(O_LO[0] + (class << 4) + high, low) + self.odds(O_LO[1] + high, low);
                let extra = (sym as u32 >> 3) * 256;
                (self.bits(h) + self.bits(l / 2) + extra + NEW_OFFSET) as u16
            });
            let row = &mut self.all()[OFFS + sym * LENS..][..LENS];
            for (l, p) in row.iter_mut().enumerate().skip(MIN_MATCH) {
                *p = by_class[LENGTH_CLASS[(l - MIN_MATCH).min(15)] as usize & 7];
            }
        }
    }

    /// Where the prices of [`State::row`] `r` are.
    #[inline(always)]
    fn seqs(&mut self, r: usize) -> *const u16 {
        debug_assert!(r < 4096);
        // SAFETY: there are 4096 rows.
        let (row, round) = unsafe {
            let row = self.at().add(SEQS + r * LENS);
            (row, *row)
        };
        if round != self.round {
            self.fill(r);
        }
        row
    }

    #[cold]
    #[inline(never)]
    fn fill(&mut self, r: usize) {
        // Lengths from here on have a byte of their own.
        let more = MIN_MATCH + lz::ML_MORE as usize;
        let mut row = [0; LENS];
        row[0] = self.round;
        let (last, high) = (r >> 4, r & 15);
        let h = self.odds(C_HI[0] + last, high) + self.odds(C_HI[1] + (last >> 4), high);
        let h = self.bits(h / 2) + SEQUENCE;
        for l in 0..16 {
            let a = self.odds(C_LO[0] + (high << 8) + last, l);
            let b = self.odds(C_LO[1] + high, l);
            row[MIN_MATCH + l] = (h + self.bits((a + b) / 2)) as u16;
        }
        let long = row[more];
        for l in more..LENS {
            row[l] = long + self.lens[1][l - more];
        }
        // SAFETY: there are 4096 rows.
        unsafe { (self.at().add(SEQS + r * LENS).cast::<[u16; LENS]>()).write(row) };
    }

    /// The price of a length byte for `v` and the bytes that follow it.
    fn length(&self, kind: usize, v: u32) -> u32 {
        if v < lz::LONG {
            self.lens[kind][v as usize] as u32
        } else {
            let (b, _, n) = lz::split_long(v);
            self.lens[kind][b as usize] as u32 + 8 * 256 * n as u32
        }
    }

    /// What the match part of a sequence adds to a key, for any length.
    fn seq(&mut self, r: usize, len: usize) -> i32 {
        let more = MIN_MATCH + lz::ML_MORE as usize;
        self.seqs(r);
        let at = |l: usize| self.get(SEQS + r * LENS + l);
        let price = if len < LENS {
            at(len)
        } else {
            at(more) - self.lens[1][0] as u32 + self.length(1, (len - more) as u32)
        };
        price as i32 * 4
    }

    /// What an offset adds to the key of a match longer than any listed.
    fn off(&self, off: u32) -> i32 {
        let sym = lz::split_offset(off).0 as usize;
        self.get(OFFS + sym * LENS + LONGEST) as i32 * 4
    }
}

/// Where in the list a literal finds how likely it is. What depends on the way
/// there is still to be added.
#[derive(Clone, Copy)]
struct Literal {
    /// For one that is not the first of its run, and for one that is.
    high: [usize; 2],
    low: usize,
}

impl Literal {
    /// For byte `b` after `p2` and `p1`.
    #[inline(always)]
    fn new(p1: u8, p2: u8, b: u8) -> Self {
        let (high, low) = (b as usize >> 4, b as usize & 15);
        let row = |r: usize| (r - LIT_HI[0]) * 16;
        Literal {
            high: [(p2, false), (p1, true)].map(|(p, f)| row(literal_high(p, 0, f)[0]) + high),
            low: high << 4 | low,
        }
    }

    /// Its price, if the byte at the last offset is `like`, and whether it
    /// starts its run.
    ///
    /// # Safety
    /// `list` must be that of [`Prices`].
    #[inline(always)]
    unsafe fn price(self, list: *const u16, like: usize, first: bool) -> i32 {
        const TABLES: [usize; 3] = [
            (LIT_HI[1] - LIT_HI[0]) * 16,
            (LIT_LO[0] - LIT_HI[0]) * 16,
            (LIT_LO[1] - LIT_HI[0]) * 16,
        ];
        let [b, c, d] = TABLES;
        let (f, half) = (first as usize, self.low >> 4);
        // SAFETY: the sums are what the rows would be with these, times 16,
        // and the symbol.
        unsafe {
            let high = *list.add(self.high[f] + (like & 0xf0)) as usize
                + *list.add(b + (f << 12 | like << 4) + half) as usize;
            let low = *list.add(c + (f << 12 | (like & 0xf0) << 4) + self.low) as usize
                + *list.add(d + (f << 16 | like << 8) + self.low) as usize;
            let bits = |x: usize| *list.add(BITS + (x >> 4)) as i32;
            (bits(high) + bits(low)).min(DEAREST)
        }
    }
}

// --- parsing ---------------------------------------------------------------

/// The offsets after one is used, and which kind that was. Which it will be is
/// hard to predict, so there are no branches.
#[inline(always)]
fn use_offset([a, b, c]: [u32; 3], off: u32) -> ([u32; 3], u32) {
    let (is_a, is_b, is_c) = (off == a, off == b, off == c);
    let kind = pick(is_a, 0, pick(is_b, 1, pick(is_c, 2, 3)));
    ([off, pick(is_a, b, a), pick(is_a | is_b, c, b)], kind)
}

#[inline(always)]
fn command(run: u32, kind: u32, len: u32) -> u8 {
    (kind << 6 | run.min(lz::LL_MORE) << 4 | (len - MIN_MATCH as u32).min(lz::ML_MORE)) as u8
}

/// Makes eight new ways to eight positions, the first of which has its first
/// key at `at`, some of the `W` best there. Of those with the same last offset
/// only the best stays.
///
/// # Safety
/// The CPU must have the features of `K`, and `at` be in the first list of
/// [`Path::slots`], with eight positions left.
#[inline(always)]
unsafe fn put<K: Kernel, const W: usize>(at: *mut i32, keys: K::V, steps: K::V) {
    // SAFETY: the caller vouches for both.
    unsafe {
        // What is still to be placed: the new way, and after that the one it
        // took the place of, unless that had the same offset.
        let (mut key, mut step) = (keys, steps);
        for w in 0..W {
            let (k, m) = (at.add(w * LIST), at.add((WAYS + w) * LIST));
            let (old, was) = (K::load(k), K::load(m));
            let less = K::gt(old, key);
            K::store(k, K::min(old, key));
            K::store(m, K::pick(less, step, was));
            if w + 1 < W {
                key = K::or(K::alike(was, steps), K::max(old, key));
                step = K::pick(less, was, step);
            }
        }
    }
}

/// Offers matches with offset `off` of each length from `l` to `len`, up to
/// [`LONGEST`], from the position that has its first key at `at`. `key` is
/// that of the way there and `prices` what lengths cost.
///
/// # Safety
/// As for [`put`], and `prices` must be a row.
#[inline(always)]
unsafe fn offer<K: Kernel, const W: usize>(
    at: *mut i32,
    prices: *const u16,
    key: i32,
    off: u32,
    mut l: usize,
    len: usize,
) {
    // SAFETY: the caller vouches for it.
    unsafe {
        let (key, off) = (K::all(key), K::all(off as i32));
        let len = len.min(LONGEST);
        let last = K::all(len as i32);
        loop {
            let lens = K::count(K::all(l as i32));
            let keys = K::add(key, K::shl::<2>(K::widen(prices.add(l))));
            let mut out = K::gt(lens, last);
            if l == 1 {
                out = K::first(out, NONE);
            }
            let steps = K::or(K::shl::<OFF_BITS>(lens), off);
            put::<K, W>(at.add(l), K::or(keys, out), steps);
            l += STEP;
            if l > len {
                break;
            }
        }
    }
}

impl Path {
    /// Offers a match longer than [`LONGEST`] from `i`.
    fn far<const W: usize>(&mut self, i: usize, mut key: i32, len: usize, off: u32) {
        let to = i + len;
        assert!(to < LIST);
        // SAFETY: `to` is in every list, and has `WAYS` places in `far`.
        unsafe {
            let keys = self.slots.as_mut_ptr().add(to);
            let steps = keys.add(WAYS * LIST);
            if key >= keys.add((W - 1) * LIST).read() {
                return;
            }
            // The last way has to go, and the others leave a place free.
            let mut taken = 0u32;
            for w in 0..W - 1 {
                let m = Match(steps.add(w * LIST).read() as u32);
                if keys.add(w * LIST).read() != NONE && m.len() == 0 {
                    taken |= 1 << m.off();
                }
            }
            let place = taken.trailing_ones();
            let far = self.far.as_mut_ptr().add(to * WAYS);
            far.add(place as usize).write([len as u32, off]);
            let mut step = Match::new(0, place).0 as i32;
            // Ways after the new one move on even if two cost the same: another
            // than the last would go otherwise, whose place may not be free.
            let mut placed = false;
            for w in 0..W {
                let (k, m) = (keys.add(w * LIST), steps.add(w * LIST));
                placed |= k.read() > key;
                if placed {
                    (key, step) = (k.replace(key), m.replace(step));
                }
            }
        }
    }
}

/// A long match, from a way to `start` up to `end`. Inside it only what goes
/// further is of interest.
#[derive(Clone, Copy, Default)]
struct Ride {
    start: usize,
    end: usize,
    off: u32,
    /// The row of its command's prices.
    row: usize,
    /// The key of the way to its start, with what the offset costs.
    key: i32,
    /// The key of the way to its end.
    full: i32,
    /// From where the other two recent offsets go further.
    stops: [usize; 2],
}

/// What to parse: `from..to` of `s`, after `state`.
#[derive(Clone, Copy)]
pub(crate) struct Part<'a> {
    s: &'a [u8],
    from: usize,
    to: usize,
    state: State,
}

/// Finds parses.
pub(crate) struct Parser {
    finder: Finder,
    /// The matches in the part, the symbols of their offsets, and where those
    /// of each position start.
    matches: Vec<Match>,
    syms: Vec<u8>,
    starts: Vec<u32>,
    path: Path,
    stats: Stats,
    prices: Prices,
    seqs: Vec<Seq>,
}

impl Parser {
    pub(crate) fn new() -> Self {
        Parser {
            finder: Finder::default(),
            matches: vec![Match::default(); MATCHES],
            syms: vec![0; MATCHES],
            starts: vec![0; PART + 1],
            path: Path {
                slots: vec![0; 2 * WAYS * LIST],
                far: vec![[0; 2]; WAYS * LIST],
                states: vec![[State::default(); WAYS]; RING],
            },
            stats: Stats::new(),
            prices: Prices::new(),
            seqs: Vec::with_capacity(PART / MIN_MATCH),
        }
    }

    /// Parses `s` and calls `out` with the matches of each part and where it
    /// ends, until that returns false.
    ///
    /// # Safety
    /// The CPU must have the features of `K`.
    #[inline(always)]
    pub(crate) unsafe fn run<K: Kernel>(
        &mut self,
        s: &[u8],
        mut out: impl FnMut(&[Seq], usize) -> bool,
    ) {
        self.finder.start(s, 0, MIN_NEW as u32, WINDOW);
        let mut state = State::new(lz::FIRST_REPS, 0, 0);
        let mut from = 0;
        while from < s.len() {
            let to = self.find(s, from);
            let part = Part { s, from, to, state };
            let mut passes = 1;
            if from == 0 {
                self.stats.guess(&s[..to]);
                self.prices.update(&self.stats, true);
                passes = 2;
            }
            for _ in 0..passes {
                // SAFETY: as the caller promises.
                unsafe { K::parse::<1>(self, &part) };
                self.count(&part);
                self.prices.update(&self.stats, false);
            }
            // SAFETY: as the caller promises.
            unsafe { K::parse::<WAYS>(self, &part) };
            state = self.count(&part);
            self.prices.fade(&mut self.stats);
            if !out(&self.seqs, to) {
                return;
            }
            from = to;
        }
    }

    /// Finds the matches of the part that starts at `from`. Returns its end.
    #[inline(always)]
    fn find(&mut self, s: &[u8], from: usize) -> usize {
        let mut to = (from + PART).min(s.len());
        let mut n = 0;
        for p in from..to {
            if n + LENS > MATCHES {
                to = p;
                break;
            }
            // SAFETY: `p` is in the block; there is room for the most
            // matches one position can have.
            let more = unsafe {
                self.finder
                    .matches(s, &mut self.matches[n..], MIN_NEW as u32)
            };
            self.finder.note(&self.matches[n..n + more]);
            n += more;
            self.starts[p - from + 1] = n as u32;
        }
        for (m, sym) in self.matches[..n].iter().zip(&mut self.syms) {
            *sym = lz::split_offset(m.off()).0;
        }
        to
    }

    /// Finds the cheapest parse of a part at the current prices, with `W` ways
    /// to each position.
    ///
    /// # Safety
    /// The CPU must have the features of `K`.
    #[inline(always)]
    unsafe fn parse<K: Kernel, const W: usize>(&mut self, part: &Part) {
        let &Part { s, from, to, state } = part;
        let n = to - from;
        let text = Bytes(s);
        // For matches that may be long: looking past the end of the part, where
        // they are cut, would take time in proportion to the block for each.
        let in_part = Bytes(&s[..to]);
        assert!(0 < n && n <= PART);
        let slots = self.path.slots.as_mut_ptr();
        let far = self.path.far.as_mut_ptr();
        let states = self.path.states.as_mut_ptr().cast::<State>();
        let (matches, syms) = (self.matches.as_ptr(), self.syms.as_ptr());
        let starts = self.starts.as_ptr();
        let list = self.prices.at().cast_const();
        let (wary, slack) = match W {
            1 => (WARY * 4, SLACK[0]),
            _ => (0, SLACK[1]),
        };
        // SAFETY: the caller vouches for the CPU. Positions are at most `n`,
        // and all lengths end there or are at most `LENS + STEP`, for which
        // there is room. Matches come before where they are used. Rows and
        // columns of prices are made of bytes, commands and symbols, all in
        // range.
        unsafe {
            for w in 0..W {
                std::slice::from_raw_parts_mut(slots.add(w * LIST), n + LENS + STEP).fill(NONE);
            }
            slots.write(FREE << 2);
            slots.add(WAYS * LIST).write(Match::new(1, 0).0 as i32);
            // The step to the start is a literal, which adds one to this.
            states.add((RING - 1) * WAYS).write(State {
                tag: state.tag.wrapping_sub(1 << 8),
                ..state
            });
            let ones = K::count(K::all(1));
            let (mut i, mut reach) = (0, 0);
            let mut ride = Ride::default();
            // Up to where the ride goes for ways with keys above this.
            let (mut until, mut above) = (0, 0);
            while i < n {
                let at = from + i;
                let here = slots.add(i);
                let start = *starts.add(i) as usize;
                let count = *starts.add(i + 1) as usize - start;
                let near = matches.add(start);
                let longest = pick(count > 0, (*near).len() as usize, 0);
                let mut best = here.read();
                if i < until && best > above {
                    if !self.leaves(part, i, &ride) {
                        i += 1;
                        continue;
                    }
                    // Here the ride ends early.
                    let len = i - ride.start;
                    if len > LONGEST {
                        let key = ride.key + self.prices.seq(ride.row, len);
                        self.path.far::<W>(ride.start, key, len, ride.off);
                    }
                    best = here.read();
                }
                // A match passes over this position for no more than it took
                // to get here, and none from here goes further.
                let passed = here.add(1).read() >> 2 <= (best >> 2) + slack && i + longest <= reach;
                if best == NONE || passed {
                    i += 1;
                    continue;
                }
                let brief = i + 4 > n;
                let back = |k: usize| if at >= k { s[at - k] } else { 0 };
                let literal = Literal::new(back(1), back(2), s[at]);
                // The longest match with a recent offset, and which it is.
                let (mut most, mut which) = (0, 0);
                let led = states.add(i % RING * WAYS);
                for w in 0..W {
                    let key = here.add(w * LIST).read();
                    if key == NONE {
                        break;
                    }
                    // Where this way has led.
                    let m = Match(here.add((WAYS + w) * LIST).read() as u32);
                    let (mut len, mut off) = (m.len(), m.off());
                    if len == 0 {
                        [len, off] = far.add(i * WAYS + off as usize).read();
                    }
                    let before = (i.wrapping_sub(len as usize) % RING * WAYS) | (key & 3) as usize;
                    let before = states.add(before).read();
                    let by_literal = len == 1;
                    let rep = pick(by_literal, before.reps[0], off);
                    let (reps, kind) = use_offset(before.reps, rep);
                    let cmd = command(before.run(), kind, len.max(2)) as u32;
                    let tag = pick(by_literal, before.tag.wrapping_add(1 << 8), cmd);
                    let state = State { reps, tag };
                    led.add(w).write(state);
                    // A literal, or matches with the last offset.
                    let run = state.run();
                    let (mut like, mut same) = (0, 0);
                    if rep as usize <= at {
                        let then = at - rep as usize;
                        like = s.as_ptr().add(then).read() as usize;
                        same = if at + 32 <= s.len() {
                            text.common32(then, at) as usize
                        } else {
                            text.common(then, at).min(32)
                        };
                    }
                    let price = literal.price(list, like, run == 0)
                        + *list.add(STEPS + run.min(511) as usize) as i16 as i32
                        + LITERAL as i32;
                    let base = key & !3 | w as i32;
                    // Right after a match, the byte it would go on with is
                    // another: else it would have been longer.
                    let fresh = run == 0 && i > 0;
                    let literal = pick(fresh & (same > 0), NONE, base + price * 4);
                    let mut len = pick(fresh | brief, 0, same);
                    if len == 32 && at + 32 < to {
                        len += in_part.common(at + 32 - rep as usize, at + 32);
                    }
                    let len = len.min(n - i);
                    let row = state.row(0);
                    let prices = self.prices.seqs(row);
                    let keys = K::add(K::all(base), K::shl::<2>(K::widen(prices.add(1))));
                    let keys = K::or(keys, K::gt(ones, K::all(len as i32)));
                    let steps = K::or(K::shl::<OFF_BITS>(ones), K::all(rep as i32));
                    put::<K, W>(here.add(1), K::first(keys, literal), steps);
                    if len > STEP {
                        K::offer::<W>(here, prices, base, rep, STEP + 1, len);
                        if len > LONGEST {
                            self.long::<W>(i, base, row, rep, len);
                        }
                    }
                    which = pick(len > most, w << 2, which);
                    most = most.max(len);
                    if brief {
                        continue;
                    }
                    // Matches with the other two.
                    let now = text.u32(at);
                    let mut hits = 0;
                    for (kind, &off) in reps.iter().enumerate().skip(1) {
                        let off = off as usize;
                        let then = text.u32(at - off.min(at));
                        hits |= (((now ^ then) << 16 == 0) as usize & (off <= at) as usize) << kind;
                    }
                    while hits != 0 {
                        let kind = hits.trailing_zeros();
                        hits &= hits - 1;
                        let off = reps[kind as usize];
                        // A cheaper way may have been continued with it.
                        let mut again = false;
                        for v in 0..w {
                            for r in (*led.add(v)).reps {
                                again |= r == off;
                            }
                        }
                        if again {
                            continue;
                        }
                        let len = in_part.common(at - off as usize, at);
                        let row = state.row(kind);
                        let prices = self.prices.seqs(row);
                        K::offer::<W>(here, prices, base, off, 1, len);
                        if len > LONGEST {
                            self.long::<W>(i, base, row, off, len);
                        }
                        which = pick(len > most, w << 2 | kind as usize, which);
                        most = most.max(len);
                    }
                }
                // New offsets are for the cheapest way only.
                let mut off = 0;
                if !brief && count > 0 {
                    let state = *led;
                    let base = (best & !3) + wary;
                    let row = state.row(3);
                    let prices = self.prices.seqs(row);
                    let key = K::all(base);
                    let known = longest.min(n - i);
                    let last = K::all(known as i32);
                    let mut l = 1;
                    loop {
                        let lens = K::count(K::all(l as i32));
                        let (mut offs, mut extra) = (K::all(0), K::all(0));
                        // The nearest one that is long enough for each.
                        for k in 0..count {
                            let m = *near.add(k);
                            if (m.len() as usize) < l {
                                break;
                            }
                            let m = K::all(m.0 as i32);
                            let sym = *syms.add(start + k) as usize;
                            let price = K::widen(list.add(OFFS + sym * LENS + l));
                            let less = K::gt(lens, K::shr::<OFF_BITS>(m));
                            offs = K::pick(less, offs, m);
                            extra = K::pick(less, extra, price);
                        }
                        let price = K::add(extra, K::widen(prices.add(l)));
                        let mut out = K::gt(lens, last);
                        if l == 1 {
                            out = K::or(out, K::gt(K::all(MIN_NEW as i32), lens));
                        }
                        let offs = K::shr::<LEN_BITS>(K::shl::<LEN_BITS>(offs));
                        put::<K, W>(
                            here.add(l),
                            K::or(K::add(key, K::shl::<2>(price)), out),
                            K::or(K::shl::<OFF_BITS>(lens), offs),
                        );
                        l += STEP;
                        if l > known {
                            break;
                        }
                    }
                    let mut len = known;
                    off = (*near).off();
                    if longest == LONGEST {
                        (len, off) = self.longer::<W>(part, i, base, row, state.reps, off);
                    }
                    which = pick(len > most, 3, which);
                    most = most.max(len);
                }
                if i + most > reach {
                    reach = i + most;
                    if most >= RIDE {
                        let (w, kind) = (which >> 2, which & 3);
                        let state = *led.add(w);
                        let mut key = here.add(w * LIST).read() & !3 | w as i32;
                        if kind == 3 {
                            key += wary + self.prices.off(off);
                        } else {
                            off = state.reps[kind];
                        }
                        ride =
                            self.ride(part, i, key, state.row(kind as u32), state.reps, off, most);
                        until = reach - RIDE_END;
                        above = ride.full | 3;
                    }
                }
                i += if most >= NICE { most } else { 1 };
            }
        }
        self.trace(from, n);
    }

    /// Walks back along the cheapest way to the end of a part of `n` bytes
    /// that starts at `from`, and lists its matches.
    fn trace(&mut self, from: usize, n: usize) {
        self.seqs.clear();
        let (mut i, mut w) = (n, 0);
        if self.path.slots[n] == NONE {
            // Costs went off the scale, which the one of a part that is all
            // literals cannot.
            return;
        }
        while i > 0 {
            let m = Match(self.path.slots[(WAYS + w) * LIST + i] as u32);
            w = self.path.slots[w * LIST + i] as usize % WAYS;
            let [len, off] = match m.len() {
                0 => self.path.far[i * WAYS + m.off() as usize],
                l => [l, m.off()],
            };
            if len > 1 {
                self.seqs.push(Seq {
                    pos: (from + i) as u32 - len,
                    len,
                    off,
                });
            }
            i -= len as usize;
        }
        self.seqs.reverse();
    }

    /// Offers a match that is longer than [`LONGEST`], whole and a little
    /// shorter. `key` is for what comes before its length.
    #[inline(never)]
    fn long<const W: usize>(&mut self, i: usize, key: i32, row: usize, off: u32, len: usize) {
        for l in (len - SHORTER).max(LONGEST + 1)..=len {
            let key = key + self.prices.seq(row, l);
            self.path.far::<W>(i, key, l, off);
        }
    }

    /// The nearest match is as long as the finder tells. It may be longer
    /// still, and an older one longer than it: offers those. Returns the
    /// length and offset of the longest.
    #[inline(never)]
    fn longer<const W: usize>(
        &mut self,
        part: &Part,
        i: usize,
        key: i32,
        row: usize,
        reps: [u32; 3],
        off: u32,
    ) -> (usize, u32) {
        let text = Bytes(&part.s[..part.to]);
        let (at, room) = (part.from + i, part.to - part.from - i);
        let mut best = (LONGEST.min(room), off);
        let mut off = off as usize;
        for _ in 0..OLDER {
            let len = text.common(at - off, at);
            if len > best.0 && !reps.contains(&(off as u32)) {
                best = (len, off as u32);
                let key = key + self.prices.off(off as u32);
                self.long::<W>(i, key, row, off as u32, len);
            }
            match self.finder.older(at - off) {
                0 => break,
                next => off += next,
            }
        }
        best
    }

    /// Starts a ride on a match of `len` from `i`, whose key is `key` before
    /// its length.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn ride(
        &mut self,
        part: &Part,
        i: usize,
        key: i32,
        row: usize,
        reps: [u32; 3],
        off: u32,
        len: usize,
    ) -> Ride {
        let (s, end) = (part.s, i + len);
        let full = key + self.prices.seq(row, len);
        let [_, a, b] = use_offset(reps, off).0;
        // From where the other recent offsets lead further than this match.
        let stops = [a, b].map(|off| {
            let last = part.from + end;
            let off = off as usize;
            if last >= part.to || off > last {
                return 0;
            }
            let mut p = last + 1;
            while p > part.from + i && p > off && s[p - 1] == s[p - 1 - off] {
                p -= 1;
            }
            if p + 8 > last + 1 { 0 } else { p - part.from }
        });
        Ride {
            start: i,
            end,
            off,
            row,
            key,
            full,
            stops,
        }
    }

    /// Whether something from `i` goes further than the ride.
    #[inline(always)]
    fn leaves(&self, part: &Part, i: usize, ride: &Ride) -> bool {
        if i == ride.stops[0] || i == ride.stops[1] {
            return true;
        }
        let (start, end) = (self.starts[i] as usize, self.starts[i + 1] as usize);
        let last = part.from + ride.end;
        if start == end || last >= part.to {
            return false;
        }
        let longest = self.matches[start];
        if i + longest.len() as usize > ride.end {
            return true;
        }
        if longest.len() < MAX_LEN {
            return false;
        }
        let (s, at) = (part.s, part.from + i);
        let mut off = longest.off() as usize;
        for _ in 0..OLDER {
            // Most differ where the ride ends, if not before.
            if off != ride.off as usize
                && s[last] == s[last - off]
                && s[at..=last] == s[at - off..=last - off]
            {
                return true;
            }
            match self.finder.older(at - off) {
                0 => break,
                next => off += next,
            }
        }
        false
    }

    /// Counts the symbols of the parse. Returns where it leads.
    #[inline(always)]
    fn count(&mut self, part: &Part) -> State {
        let &Part {
            s,
            from,
            to,
            mut state,
        } = part;
        let c = &mut self.stats;
        c.now.fill([0; 16]);
        let mut at = from;
        let back = |i: usize, o: usize| if i >= o { s[i - o] } else { 0 };
        let end = Seq {
            pos: to as u32,
            len: 0,
            off: 0,
        };
        for q in self.seqs.iter().chain([&end]) {
            let pos = q.pos as usize;
            let last = state.reps[0] as usize;
            for (i, &b) in (at..).zip(&s[at..pos]) {
                let first = i == at;
                let near = back(i, if first { 1 } else { 2 });
                c.literal(near, back(i, last), first, b);
            }
            let run = (pos - at) as u32;
            if q.len == 0 {
                // A run that goes on in the next part starts over there.
                return State::new(state.reps, run, state.cmd());
            }
            let (reps, kind) = use_offset(state.reps, q.off);
            let cmd = command(run, kind, q.len);
            c.command(state.cmd(), cmd);
            if run >= lz::LL_MORE {
                c.length(0, run - lz::LL_MORE);
            }
            let more = MIN_MATCH as u32 + lz::ML_MORE;
            if q.len >= more {
                c.length(1, q.len - more);
            }
            if kind == 3 {
                let class = LENGTH_CLASS[cmd as usize & 15] as usize;
                c.offset(class, lz::split_offset(q.off).0);
            }
            state = State::new(reps, 0, cmd);
            at = pos + q.len as usize;
        }
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However many ways cost the same, each one that stays must keep its own
    /// length and offset.
    #[test]
    fn long_matches_keep_their_places() {
        let mut path = Parser::new().path;
        let to = 1000;
        let mut x = 1u32;
        for _ in 0..1000 {
            for w in 0..WAYS {
                path.slots[w * LIST + to] = NONE;
            }
            let mut offered = Vec::new();
            for off in 1..20 {
                x = x.wrapping_mul(0x9E37_79B1).wrapping_add(0x7F4A_7C15);
                let (key, len) = ((x >> 30) as i32 - 10, LONGEST as u32 + 1 + (x >> 20 & 63));
                path.far::<WAYS>(to - len as usize, key, len as usize, off);
                offered.push((key, [len, off]));

                let ways: Vec<_> = (0..WAYS)
                    .map(|w| (path.slots[w * LIST + to], w))
                    .filter(|&(key, _)| key != NONE)
                    .map(|(key, w)| {
                        let m = Match(path.slots[(WAYS + w) * LIST + to] as u32);
                        assert_eq!(m.len(), 0);
                        (key, path.far[to * WAYS + m.off() as usize])
                    })
                    .collect();
                // The best of them, each once.
                let mut keys: Vec<_> = offered.iter().map(|o| o.0).collect();
                keys.sort_unstable();
                keys.truncate(WAYS);
                assert!(ways.iter().map(|w| w.0).eq(keys));
                for (i, way) in ways.iter().enumerate() {
                    assert!(offered.contains(way) && !ways[..i].contains(way));
                }
            }
        }
    }

    /// Rows worked out long ago must not look fresh when the number of their
    /// round comes again.
    #[test]
    fn rounds_start_over() {
        let src = crate::lz::tests::corpus().swap_remove(8);
        let mut p = Parser::new();
        let mut parse = |left: u16| {
            // As if all rows were from the third round.
            p.prices.all()[SEQS..OFFS].fill(3);
            p.prices.round = u16::MAX - left;
            let mut all = Vec::new();
            let more = |seqs: &[Seq], _| {
                all.extend_from_slice(seqs);
                true
            };
            // SAFETY: this asks nothing of the CPU.
            unsafe { p.run::<Plain>(&src, more) };
            (all, p.prices.round)
        };
        let want = parse(1000).0;
        for left in 0..3 {
            let (seqs, round) = parse(left);
            assert!((3..10).contains(&round));
            assert!(seqs == want, "{left} rounds left");
        }
    }
}
