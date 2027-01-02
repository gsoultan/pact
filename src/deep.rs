//! The format of level 9, pressa's strongest LZ coder, and the model behind it.
//! `deepparse` finds the matches, `deepenc` writes them and `deepdec` reads
//! them.
//!
//! Blocks, chunks, sequences, recent offsets and long lengths are those of
//! `lz`, except that a match may be as short as two bytes. What differs is how
//! they are coded. The coder of `lz` sends fixed codes with every chunk. This
//! one learns as it goes: everything but the extra bits of offsets is a stream
//! of bytes, and each byte is predicted from what was coded before it. Where
//! that does not save enough for the time it takes, a chunk may have fixed codes
//! as well.
//!
//! ```text
//! u8      flags: bit 0 plain literals are deltas, bit 1 new weights follow,
//!         bit 2 a start for literals follows, bits 3 to 5 commands, length
//!         bytes and offset symbols have fixed codes
//! u8      how long a run of literals must be to be plain, or 0 for never
//! varint  sequences, varint literals after the last one
//! varint  plain literals
//! varint  bytes of extra bits, varint long length bytes, varint words
//! if flag bit 1: 32 weights of 5 bits, the first in the lowest bits
//! if flag bit 2: a section with a start                 (see `huff`)
//! 4 u64   the coder's states
//! the words, u32 each
//! if flag bit 3: a section with the commands
//! if flag bit 4: a section with the length bytes of runs, and one with those
//!                of matches
//! if flag bit 5: a section with the offset symbols
//! if plain literals > 0: a section with them
//! the extra bits, then the long length bytes
//! ```
//!
//! The words hold four streams, one after the other: a command for each
//! sequence, the length bytes, the symbols of new offsets, and the literals
//! that are not plain. Those are the ones in short runs: long runs gain the
//! least from prediction and take the longest to decode. Streams with fixed
//! codes are left out, and the model learns nothing from them.
//!
//! # Prediction
//!
//! A byte is coded as two halves, the high one first. A half is one of 16
//! symbols, and a [`Row`] holds how likely each is. Two rows predict every
//! half. Each belongs to a context, something known about the byte, such as
//! what the last command was. The counts used are the average of both rows,
//! and then both move a step towards the symbol that came: the first by 1/32
//! of the way, the second by 1/64.
//!
//! The low halves of literals are different in one way: how much each of
//! their rows counts depends on the high half and is sent with the chunk.
//!
//! What predicts a literal is above all the byte at the most recent offset. The
//! one right before it would tell more about text, but if that is a literal as
//! well, the decoder would have to finish it first. So only the first literal of
//! a run knows it. The others know the one before that, and of these only the
//! high half.
//!
//! # Starts
//!
//! A block starts with nothing learned. For literals, the first chunk that may
//! predict any can say how often each byte comes, and all their rows start from
//! that. Everything else starts from what is typical.
//!
//! # Lanes
//!
//! The first three streams are cut in four equal parts, and coding takes one
//! byte from each in turn. That way a byte does not depend on the one coded
//! just before it, and the decoder can work on several at any time. Bytes left
//! over at the end continue the fourth part.
//!
//! # Coding
//!
//! Halves drive a range asymmetric numeral system (rANS) with counts out of
//! 2^15. There are four states. Lanes 0 to 3 use one each, left-over bytes and
//! literals take turns, and each stream starts over at state 0. After both
//! halves of a byte, a state below 2^31 takes the next word in at the bottom.
//! When all is read, every state is back at 2^31.

use crate::lz;

/// The shortest match.
pub(crate) const MIN_MATCH: usize = 2;

pub(crate) const FLAG_DELTA: u8 = 1;
pub(crate) const FLAG_WEIGHTS: u8 = 2;
pub(crate) const FLAG_START: u8 = 4;
/// The commands, the length bytes and the offset symbols have codes of their
/// own instead of being predicted.
pub(crate) const FLAG_FIXED: [u8; 3] = [8, 16, 32];
/// Length bytes have two codes then. The second is for those of matches, which
/// have contexts from here on in the list that [`list_contexts`] makes.
pub(crate) const OF_MATCH: u8 = 16;

/// Counts are out of `1 << F_BITS`.
pub(crate) const F_BITS: u32 = 15;
pub(crate) const TOTAL: u32 = 1 << F_BITS;
/// States are at least this between bytes, and below it times 2^32.
pub(crate) const LOW: u64 = 1 << 31;
/// Bytes coded side by side.
pub(crate) const LANES: usize = 4;

/// What a row adds up to without the count of one that every symbol gets.
pub(crate) const ROW_SUM: i16 = (TOTAL - 16) as i16;

/// How many of the counts belong to the symbols below each: entry `i` never
/// decreases with `i`. In counted rows, each symbol's own count of one is in
/// there too. Bare rows get those when they are used.
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C, align(32))]
pub(crate) struct Row(pub(crate) [i16; 16]);

/// A row that is certain of symbol `s`, or for `s` of 16, one that finds all
/// equally likely.
const fn row(s: usize, counted: bool) -> Row {
    let mut t = [0; 16];
    let mut i = 0;
    while i < 16 {
        t[i] = if s == 16 {
            (i as i32 * ROW_SUM as i32 / 16) as i16
        } else if i > s {
            ROW_SUM
        } else {
            0
        };
        if counted {
            t[i] += i as i16;
        }
        i += 1;
    }
    Row(t)
}

const fn rows(counted: bool) -> [Row; 17] {
    let mut t = [Row([0; 16]); 17];
    let mut s = 0;
    while s <= 16 {
        t[s] = row(s, counted);
        s += 1;
    }
    t
}

/// What counted and bare rows move towards, by symbol, and at 16 what those of
/// literals start as unless a block says something else.
pub(crate) static COUNTED: [Row; 17] = rows(true);
pub(crate) static BARE: [Row; 17] = rows(false);

/// Sixteen shares, one for each symbol, from 0 to 15: nothing, then 16, and
/// from there on each is larger than the last by the square root of two.
pub(crate) type Shares = [u8; 16];
/// What the halves of some kind of byte start from: the shares of the high
/// half, then those of the low half for each high one.
pub(crate) type Start = [Shares; 17];
pub(crate) const START_LEN: usize = size_of::<Start>();
/// What literals start from unless the block says something else.
pub(crate) const NO_START: Start = [[0; 16]; 17];

pub(crate) static SHARES: [u16; 16] = [
    0, 16, 23, 32, 45, 64, 91, 128, 181, 256, 362, 512, 724, 1024, 1448, 2048,
];

/// The row that gives each symbol its share, or the same to all if there are
/// none.
const fn divide(shares: &Shares, counted: bool) -> Row {
    let mut t = row(16, counted);
    let (mut sum, mut i) = (0, 0);
    while i < 16 {
        sum += SHARES[shares[i] as usize & 15] as u32;
        i += 1;
    }
    let (mut below, mut i) = (0, 0);
    while sum > 0 && i < 16 {
        t.0[i] = (below * ROW_SUM as u32 / sum) as i16 + if counted { i as i16 } else { 0 };
        below += SHARES[shares[i] as usize & 15] as u32;
        i += 1;
    }
    t
}

/// Where commands, the lengths of runs, those of matches, and offset symbols
/// start from: what is typical of the first 128 KiB of all kinds of files.
/// Literals have nothing typical.
#[rustfmt::skip]
const STARTS: [[u64; 17]; 4] = [
    // The high halves of commands, and the low ones by those.
    [
        0x1dab75374427fdae,
        0xacaaadadaaaaaaaf, 0xdfaaab765845586f, 0xfaaac8656546966f, 0xffcb98666669797f,
        0xeddaaaa8898778af, 0xdfb99b667754688e, 0xfdbaea968566b68e, 0xfebba8655465559f,
        0xfeebbab8989877af, 0xdfba9c656743575c, 0xfdbae9768655a67d, 0xfebaa865545444ad,
        0x18ddcdbc9b9888af, 0x1ccedeccab98898f, 0x1acdedcba999978f, 0x1bdfdebcaa98777f,
    ],
    // The length bytes of runs.
    [
        0xf643111111111111,
        0xfedcb9a889656553, 0xfeecdccbbababca9, 0xfefefeedfddcdcdc, 0xdcdbdbcbcfdacaca,
        0xfdecebececebdbda, 0xdbffdaddd9dacad9, 0xf9fbecf9eaebfaea, 0xfaebfaebeafbfafa,
        0xeafbebfafaecead9, 0xfdfbfcccebebdbdc, 0xfdfbdcfaecebecdb, 0xebdbdacadcd9dbf9,
        0xfdebedffeefdfcfd, 0xdcecfceadcdcecfd, 0xfba8666544433211, 0xf555555555555555,
    ],
    // The length bytes of matches.
    [
        0xfb98542232111191,
        0xeeeffdeccdccccbb, 0xeffeeffedefedded, 0xdeeedfeeeedecdfe, 0xefeeeeeeddddcddd,
        0xeedeeffebccccdee, 0xfeddcefeddddeefe, 0xdddcddfececccede, 0xddddddefeececdee,
        0xefdccddddeceffee, 0xeeffeedededeeefd, 0xdceccefecacbbbdd, 0xfffeebddceeefefe,
        0xdfcebbdedbeecdee, 0xbbacccab9decdebf, 0xfa87543221122111, 0xf222222222222222,
    ],
    // The symbols of offsets.
    [
        0xceeeffd111111111,
        0xce8d8bbddddededf, 0xcdcfcdcfcdcfcfcf, 0xcdbebdcecdcfcdcf, 0xbdcebdbfcdcecdcf,
        0xcdcecdcfcdcfcdcf, 0xcdcfcdcfcdcecdcf, 0xcdcfcdcf9a9b9a9c, 0xcdcfcdcfcdcfcdcf,
        0xcdcfcdcfcdcfcdcf, 0xcdcfcdcfcdcfcdcf, 0xcdcfcdcfcdcfcdcf, 0xcdcfcdcfcdcfcdcf,
        0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff,
    ],
];

/// The shares that the digits of `row` stand for.
const fn digits(row: u64) -> Shares {
    let mut t = [0; 16];
    let mut i = 0;
    while i < 16 {
        t[i] = (row >> (60 - 4 * i)) as u8 & 15;
        i += 1;
    }
    t
}

/// The same as shares.
pub(crate) static TYPICAL: [Start; 4] = {
    let mut t = [[[0; 16]; 17]; 4];
    let mut i = 0;
    while i < 4 * 17 {
        t[i / 17][i % 17] = digits(STARTS[i / 17][i % 17]);
        i += 1;
    }
    t
};

/// The same as rows.
static FIRST: [[Row; 17]; 4] = {
    let mut t = [[Row([0; 16]); 17]; 4];
    let mut i = 0;
    while i < 4 * 17 {
        t[i / 17][i % 17] = divide(&digits(STARTS[i / 17][i % 17]), true);
        i += 1;
    }
    t
};

/// Moves `q` a step of 1/2^`R` of the way to `to`. Entries that were apart
/// stay apart: none moves by more than the gap to the next one shrinks.
#[inline(always)]
fn nudge<const R: u32>(q: &mut Row, to: &Row) {
    for (q, to) in q.0.iter_mut().zip(&to.0) {
        *q += (*to - *q) >> R;
    }
}

/// Counts for all symbols: `s` owns `f[s]..f[s + 1]`, which is never empty.
pub(crate) type Counts = [u16; 17];

/// The average of two counted rows.
#[inline(always)]
pub(crate) fn average([a, b]: &[Row; 2]) -> Counts {
    let mut f = [TOTAL as u16; 17];
    for i in 0..16 {
        f[i] = (a.0[i] as u16 + b.0[i] as u16 + 1) >> 1;
    }
    f
}

/// The mix of two bare rows by weight `k`.
#[inline(always)]
pub(crate) fn blend([a, b]: &[Row; 2], k: u8) -> Counts {
    let [v, w] = WEIGHTS[k as usize & 31];
    let mut f = [TOTAL as u16; 17];
    for i in 0..16 {
        f[i] = share(a.0[i] as u16, v) + share(b.0[i] as u16, w) + i as u16;
    }
    f
}

/// The part of `x` that a weight of `w` lets count.
#[inline(always)]
pub(crate) fn share(x: u16, w: u16) -> u16 {
    ((x as u32 * w as u32) >> 16) as u16
}

/// For each of the 32 weights, how much the two rows count, out of 2^16. A
/// pair adds up to less than that, so a mix never exceeds the sum of a row.
pub(crate) static WEIGHTS: [[u16; 2]; 32] = {
    let mut t = [[0; 2]; 32];
    let mut k = 0;
    while k < 32 {
        let w = k as u32 * 65535 / 31;
        t[k] = [w as u16, (65535 - w) as u16];
        k += 1;
    }
    t
};

/// Weights for the low halves of literals, by [`weight`].
pub(crate) type Weights = [u8; 32];
/// Equal weights, before a block sends any.
pub(crate) const EVEN: Weights = [16; 32];

/// Which weight is for a literal: by whether it is the first of its run and by
/// its high half.
#[inline(always)]
pub(crate) fn weight(first: bool, high: usize) -> usize {
    (first as usize) << 4 | high
}

// --- the tables of rows ----------------------------------------------------

/// Where each table starts in the list of rows. A pair is the two tables that
/// predict a half.
const CMD_HI: [usize; 2] = [0, 256];
const CMD_LO: [usize; 2] = [512, 4608];
const LEN_HI: [usize; 2] = [4864, 4896];
const LEN_LO: [usize; 2] = [4928, 5952];
const OFF_HI: [usize; 2] = [6464, 6496];
const OFF_LO: [usize; 2] = [6624, 6752];
pub(crate) const LIT_HI: [usize; 2] = [6880, 7392];
/// The tables from here on are bare.
pub(crate) const LIT_LO: [usize; 2] = [7904, 8416];
pub(crate) const ROWS: usize = 16608;
/// Rows after those, for the fast decoder to keep things in that it wants to
/// find near them.
pub(crate) const SPARE: usize = 12;

/// Which rows belong to commands, length bytes and offset symbols.
pub(crate) const PARTS: [std::ops::Range<usize>; 3] = [
    CMD_HI[0]..LEN_HI[0],
    LEN_HI[0]..OFF_HI[0],
    OFF_HI[0]..LIT_HI[0],
];

/// Every row there is.
pub(crate) struct Rows(Vec<Row>);

/// Fills a table for low halves with what those start from. Its rows have the
/// high half in the four bits of their number from bit `at` on.
#[inline(always)]
fn by_high(table: &mut [Row], start: &[Row; 17], at: u32) {
    for (i, row) in table.iter_mut().enumerate() {
        *row = start[1 + (i >> at & 15)];
    }
}

impl Rows {
    pub(crate) fn new() -> Self {
        Rows(vec![COUNTED[16]; ROWS + SPARE])
    }

    /// Forgets what the block before left in all rows but those of literals.
    #[inline(always)]
    pub(crate) fn reset(&mut self) {
        let t = &mut self.0;
        let [cmds, runs, lens, offs] = &FIRST;
        t[CMD_HI[0]..CMD_LO[0]].fill(cmds[0]);
        by_high(&mut t[CMD_LO[0]..CMD_LO[1]], cmds, 8);
        by_high(&mut t[CMD_LO[1]..LEN_HI[0]], cmds, 4);
        for (m, start) in [runs, lens].into_iter().enumerate() {
            for hi in LEN_HI {
                t[hi + (m << 4)..][..16].fill(start[0]);
            }
            by_high(&mut t[LEN_LO[0] + (m << 9)..][..512], start, 5);
            by_high(&mut t[LEN_LO[1] + (m << 8)..][..256], start, 4);
        }
        t[OFF_HI[0]..OFF_LO[0]].fill(offs[0]);
        by_high(&mut t[OFF_LO[0]..LIT_HI[0]], offs, 3);
    }

    /// Makes `start` what literals start from. No shares at all is for when
    /// nothing is known.
    #[inline(always)]
    pub(crate) fn reset_literals(&mut self, start: &Start) {
        let t = &mut self.0;
        t[LIT_HI[0]..LIT_LO[0]].fill(divide(&start[0], true));
        let low = start.map(|s| divide(&s, false));
        by_high(&mut t[LIT_LO[0]..ROWS], &low, 0);
    }

    /// The rows for literals, which the encoder may have to put back.
    pub(crate) fn literals(&mut self) -> &mut [Row] {
        &mut self.0[LIT_HI[0]..ROWS]
    }

    /// The rows before those, which it may have to put back too.
    pub(crate) fn others(&mut self) -> &mut [Row] {
        &mut self.0[..LIT_HI[0]]
    }

    /// The rows that predict nothing.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn spare(&mut self) -> &mut [Row] {
        &mut self.0[ROWS..]
    }

    #[inline(always)]
    pub(crate) fn get(&self, r: [usize; 2]) -> [Row; 2] {
        r.map(|r| self.0[r])
    }

    /// Moves the rows `r`, which held `was`, towards `to`.
    #[inline(always)]
    pub(crate) fn learn(&mut self, r: [usize; 2], mut was: [Row; 2], to: &Row) {
        nudge::<5>(&mut was[0], to);
        nudge::<6>(&mut was[1], to);
        self.0[r[0]] = was[0];
        self.0[r[1]] = was[1];
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn as_mut_ptr(&mut self) -> *mut Row {
        self.0.as_mut_ptr()
    }
}

/// Half a byte that is about to become part of a row's number. The decoder
/// finds halves in a form that makes this cheaper than having the half itself.
pub(crate) trait Half: Copy {
    /// The half times 2^`n`.
    fn shl(self, n: u32) -> usize;
    fn is(self, half: usize) -> bool;
}

impl Half for usize {
    #[inline(always)]
    fn shl(self, n: u32) -> usize {
        self << n
    }
    #[inline(always)]
    fn is(self, half: usize) -> bool {
        self == half
    }
}

/// The rows for the high half of a literal: given the byte `like` at the most
/// recent offset, whether it is the first of its run, and another byte, `near`.
/// That is the one right before the first of a run. For the others it is the
/// one before that: having to wait for each literal before the next can start
/// takes the decoder much longer.
#[inline(always)]
pub(crate) fn literal_high(near: u8, like: u8, first: bool) -> [usize; 2] {
    let (f, like) = (first as usize, like as usize);
    [
        LIT_HI[0] + (f << 8) + (near as usize & 0xf0) + (like >> 4),
        LIT_HI[1] + (f << 8) + like,
    ]
}

/// The rows for its low half, given the high half too. These do without the
/// other byte, also for the decoder's sake.
#[inline(always)]
pub(crate) fn literal_low(like: u8, first: bool, high: impl Half) -> [usize; 2] {
    let (f, like) = (first as usize, like as usize);
    [
        LIT_LO[0] + (f << 8) + (like & 0xf0) + high.shl(0),
        LIT_LO[1] + (f << 12) + (like << 4) + high.shl(0),
    ]
}

// --- streams ---------------------------------------------------------------

/// A stream coded in lanes. Rows predict its bytes from what is known about
/// each and from the last two in the same lane, given as `[last, the one
/// before]`. Both are 0 at the start of a lane.
///
/// # Safety
/// The rows named must be below [`ROWS`] for any bytes.
pub(crate) unsafe trait Stream {
    /// The rows for the high half of byte `i`.
    fn high(&self, i: usize, past: [u8; 2]) -> [usize; 2];
    /// The rows for its low half.
    fn low(&self, i: usize, past: [u8; 2], high: impl Half) -> [usize; 2];
}

/// Commands: bits 6-7 which offset, bits 4-5 the literal count (3 means 3 plus
/// a length byte), bits 0-3 the match length less 2 (15 means 17 plus a length
/// byte).
pub(crate) struct Commands;

// SAFETY: each sum stays in its table, as tables are as large as the range of
// their contexts.
unsafe impl Stream for Commands {
    #[inline(always)]
    fn high(&self, _: usize, past: [u8; 2]) -> [usize; 2] {
        let [c, d] = past.map(|c| c as usize);
        [CMD_HI[0] + c, CMD_HI[1] + (c & 0xf0) + (d >> 4)]
    }
    #[inline(always)]
    fn low(&self, _: usize, past: [u8; 2], high: impl Half) -> [usize; 2] {
        let [c, d] = past.map(|c| c as usize);
        [
            CMD_LO[0] + high.shl(8) + c,
            CMD_LO[1] + high.shl(4) + (d & 15),
        ]
    }
}

/// Length bytes. The list has the high half of the command each belongs to,
/// and bit 4 set for match lengths.
pub(crate) struct Lengths<'a>(pub(crate) &'a [u8]);

// SAFETY: as above.
unsafe impl Stream for Lengths<'_> {
    #[inline(always)]
    fn high(&self, i: usize, [c, _]: [u8; 2]) -> [usize; 2] {
        let (k, c) = (self.0[i] as usize, c as usize);
        [LEN_HI[0] + (k & 16) + (c >> 4), LEN_HI[1] + (k & 31)]
    }
    #[inline(always)]
    fn low(&self, i: usize, [c, _]: [u8; 2], high: impl Half) -> [usize; 2] {
        let (k, c) = (self.0[i] as usize, c as usize);
        let same = high.is(c >> 4) as usize;
        [
            LEN_LO[0] + ((k & 16) << 5) + high.shl(5) + (same << 4) + (c & 15),
            LEN_LO[1] + ((k & 16) << 4) + high.shl(4) + (k & 15),
        ]
    }
}

/// Symbols of new offsets, as `lz` has them. The list has, for each, the
/// literal count from its command and above that the class of its match
/// length.
pub(crate) struct Offsets<'a>(pub(crate) &'a [u8]);

/// The class of a match length, from the low half of its command: lengths 2 to
/// 7, 8 to 15, and longer.
pub(crate) static LENGTH_CLASS: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7, 7];

// SAFETY: as above.
unsafe impl Stream for Offsets<'_> {
    #[inline(always)]
    fn high(&self, i: usize, [c, _]: [u8; 2]) -> [usize; 2] {
        let k = self.0[i] as usize & 31;
        let class = (k >> 2).min(3);
        [OFF_HI[0] + k, OFF_HI[1] + ((c as usize >> 3) << 2) + class]
    }
    #[inline(always)]
    fn low(&self, i: usize, [c, _]: [u8; 2], high: impl Half) -> [usize; 2] {
        let class = self.0[i] as usize >> 2 & 7;
        [
            OFF_LO[0] + high.shl(3) + class,
            OFF_LO[1] + high.shl(3) + (c as usize & 7),
        ]
    }
}

/// Lists what the length bytes and new offsets of the commands `cmds` are
/// predicted from. Returns how many of either there are.
#[inline(always)]
pub(crate) fn list_contexts(cmds: &[u8], lens: &mut [u8], offs: &mut [u8]) -> [usize; 2] {
    debug_assert!(lens.len() > 2 * cmds.len() && offs.len() > cmds.len());
    let (mut n, mut k) = (0, 0);
    for &c in cmds {
        // Written always and kept only if needed: whether one follows is hard
        // to predict.
        lens[n] = c >> 4;
        n += (c >> 4 & 3 == lz::LL_MORE as u8) as usize;
        lens[n] = c >> 4 | 16;
        n += (c & 15 == lz::ML_MORE as u8) as usize;
        offs[k] = LENGTH_CLASS[c as usize & 15] << 2 | c >> 4 & 3;
        k += (c >> 6 == 3) as usize;
    }
    [n, k]
}

/// One end of the entropy coder.
pub(crate) trait Ans {
    /// Passes half a byte with counts `f` through state `state`. The encoder
    /// is told what it is, the decoder returns it.
    fn half(&mut self, state: usize, f: &Counts, want: usize) -> usize;
    /// Both halves of a byte have gone through `state`.
    fn end(&mut self, state: usize);
}

/// Codes the stream `s`, whose bytes are in `buf` or, for the decoder, go
/// there: in each lane those from the `from`th on and before the `to`th, and
/// what is left over if `to` is past the end.
#[inline(always)]
pub(crate) fn code(
    rows: &mut Rows,
    s: &impl Stream,
    ans: &mut impl Ans,
    buf: &mut [u8],
    from: usize,
    to: usize,
) {
    let q = buf.len() / LANES;
    for t in from..q.min(to) {
        for l in 0..LANES {
            byte(rows, s, ans, buf, l * q + t, l, t);
        }
    }
    if to > q {
        for i in q * LANES..buf.len() {
            byte(rows, s, ans, buf, i, i - q * LANES, i - q * (LANES - 1));
        }
    }
}

/// Codes byte `i` of `buf`, the `t`th of its lane, through state `state`.
#[inline(always)]
fn byte(
    rows: &mut Rows,
    s: &impl Stream,
    ans: &mut impl Ans,
    buf: &mut [u8],
    i: usize,
    state: usize,
    t: usize,
) {
    let past = [1, 2].map(|n| if t >= n { buf[i - n] } else { 0 });
    let want = buf[i] as usize;
    let mut half = |r: [usize; 2], want: usize| {
        let was = rows.get(r);
        let half = ans.half(state, &average(&was), want);
        rows.learn(r, was, &COUNTED[half]);
        half
    };
    let high = half(s.high(i, past), want >> 4);
    let low = half(s.low(i, past, high), want & 15);
    buf[i] = (high << 4 | low) as u8;
    ans.end(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deepdec::Decoder;
    use crate::deepenc::Encoder;
    use crate::deepparse::PART;
    use crate::lz::tests::{corpus, noise};
    use crate::testrng::Rng;

    const FIXED: u8 = FLAG_FIXED[0] | FLAG_FIXED[1] | FLAG_FIXED[2];

    /// The coded form of `src`, if it got smaller. Both encoders must agree,
    /// and both decoders give `src` back, but only if the length is right.
    fn check(
        (e, plain): &mut (Encoder, Encoder),
        (d, slow): &mut (Decoder, Decoder),
        src: &[u8],
        what: &str,
    ) -> Option<Vec<u8>> {
        // Never more room than raw bytes: an encoder must not ask for it.
        let mut enc = Vec::with_capacity(src.len() + 1);
        enc.push(b'x');
        let (at, mut same) = (enc.as_ptr(), vec![b'x']);
        let shrank = e.encode(&mut enc, 1, src, src.len());
        let again = plain.encode(&mut same, 1, src, src.len());
        assert_eq!(again, shrank, "{what}");
        assert!(enc == same && enc.as_ptr() == at, "{what}");
        assert!(enc.len() == 1 || enc.len() <= src.len(), "{what}");
        assert_eq!(enc.len() > 1, shrank, "{what}");
        if !shrank {
            return None;
        }
        // Boxed, so that sanitizers catch reads past the end.
        let enc = enc.split_off(1).into_boxed_slice();
        for d in [d, slow] {
            let mut out = vec![0; src.len()].into_boxed_slice();
            d.decode(&mut out, &enc)
                .unwrap_or_else(|_| panic!("{what}"));
            assert!(*out == *src, "{what}");
            assert!(d.decode(&mut out[1..], &enc).is_err(), "{what}");
            let mut out = vec![0; src.len() + 1];
            assert!(d.decode(&mut out, &enc).is_err(), "{what}");
        }
        Some(enc.into())
    }

    fn encoders() -> (Encoder, Encoder) {
        (Encoder::new(), Encoder::new().plain())
    }

    fn decoders() -> (Decoder, Decoder) {
        (Decoder::new(), Decoder::new().plain())
    }

    #[test]
    fn round_trips() {
        let (mut e, mut d) = (encoders(), decoders());
        let (mut some, mut all) = (0, !0);
        for (i, src) in corpus().iter().enumerate() {
            if let Some(enc) = check(&mut e, &mut d, src, &format!("case {i}")) {
                (some, all) = (some | enc[0], all & enc[0]);
            }
        }
        assert_eq!(
            some & FIXED,
            FIXED,
            "every stream has a fixed code at times"
        );
        assert_eq!(all & FIXED, 0, "and is predicted at others");
        let text = include_bytes!("deepdec.rs");
        for n in (0..100).chain([1000, 2000, 5000]) {
            check(&mut e, &mut d, &text[..n], &format!("{n} bytes"));
            check(&mut e, &mut d, &vec![7; n], &format!("{n} sevens"));
        }
    }

    #[test]
    fn random_round_trips() {
        let mut r = Rng::new(13);
        let (mut e, mut d) = (encoders(), decoders());
        for case in 0..1000 {
            let n = r.below(5000) as usize;
            let alpha = 1 + r.below(8);
            let mut src: Vec<u8> = (0..n).map(|_| r.below(alpha) as u8).collect();
            if n > 100 && r.below(2) == 0 {
                let (a, b) = (r.below(n as u32 / 2) as usize, n / 2);
                src.copy_within(a..a + n / 4, b);
            }
            check(&mut e, &mut d, &src, &format!("case {case}"));
        }
    }

    /// Blocks that end near where parts and chunks do, and parts unlike those
    /// before them.
    #[test]
    fn parts_and_chunks_end_anywhere() {
        let mut r = Rng::new(19);
        let (mut e, mut d) = (encoders(), decoders());
        let words = corpus().swap_remove(8);
        for near in [PART, lz::CHUNK, lz::CHUNK + PART] {
            for n in [near - 1, near, near + 1, near + 3, near + 70] {
                let text: Vec<u8> = words.iter().cycle().take(n).copied().collect();
                check(&mut e, &mut d, &text, &format!("text of {n}"));
                // One match all the way, past many ends.
                check(&mut e, &mut d, &vec![1; n], &format!("ones of {n}"));
            }
        }
        // Nothing prepares the prices for the noise: it costs more than there
        // is room for, or nearly.
        let mut src = vec![0; PART];
        for n in [PART, 100, 3 * PART, 7] {
            src.extend(noise(&mut r, n));
            src.resize(src.len() + PART, 0);
            check(&mut e, &mut d, &src, &format!("noise up to {}", src.len()));
        }
        // More matches than a part has room for.
        let src: Vec<u8> = (0..9 * PART).map(|_| b'a' + r.below(2) as u8).collect();
        assert!(check(&mut e, &mut d, &src, "bits").is_some());
        // More sequences than a chunk has room for: each three bytes are from
        // another of three distances than the last.
        let mut src = noise(&mut r, 100_000);
        let mut offs = [100_000, 70_000, 33_300];
        while src.len() < 4 * PART {
            offs.swap(0, 1 + r.below(2) as usize);
            for _ in 0..3 {
                src.push(src[src.len() - offs[0]]);
            }
        }
        assert!(check(&mut e, &mut d, &src, "turns").is_some());
    }

    /// Lines with a run of literals that are easy to predict and a longer one
    /// of noise, which had better be plain. With few low halves a start pays, and
    /// with many weights do, as the byte at the last offset tells nothing.
    #[test]
    fn plain_literals_start_at_any_limit() {
        let mut r = Rng::new(23);
        let (mut e, mut d) = (encoders(), decoders());
        let mut flags = 0;
        for (limit, lows) in [8, 16, 32, 64].into_iter().flat_map(|n| [(n, 10), (n, 16)]) {
            let mut src = Vec::new();
            while src.len() < 60_000 {
                src.extend(b"\nkey: ");
                src.extend((2..limit).map(|i| i % 8 * 16 + r.below(lows) as u8));
                src.extend(b" = ");
                let n = (limit as u32 + r.below(4)) as usize;
                src.extend(noise(&mut r, n));
            }
            let enc = check(&mut e, &mut d, &src, &format!("limit {limit}")).unwrap();
            assert_eq!(enc[1], limit);
            flags |= enc[0];
        }
        assert_eq!(flags & !FIXED, FLAG_WEIGHTS | FLAG_START);
    }

    /// Digits, each with a letter that depends on it: few matches, and literals
    /// that are easy to predict.
    fn digits(r: &mut Rng, pairs: usize) -> Vec<u8> {
        let mut pair = || {
            let digit = r.below(10) as u8;
            [b'0' + digit, b'a' + 2 * digit + r.below(3) as u8]
        };
        (0..pairs).flat_map(|_| pair()).collect()
    }

    /// A start for literals has to earn what it takes.
    #[test]
    fn few_literals_have_no_start() {
        let mut r = Rng::new(29);
        let (mut e, mut d) = (encoders(), decoders());
        for (pairs, flag) in [(100, 0), (1000, FLAG_START)] {
            let src = digits(&mut r, pairs);
            let enc = check(&mut e, &mut d, &src, &format!("{pairs} pairs")).unwrap();
            assert_eq!(enc[1], 0, "no literals are plain");
            assert_eq!(enc[0] & FLAG_START, flag, "{pairs} pairs");
        }
    }

    /// A chunk without literals does not use up the start: the next one that
    /// predicts some may still bring it.
    #[test]
    fn chunks_without_literals_keep_the_start() {
        let mut r = Rng::new(31);
        let (mut e, mut d) = (encoders(), decoders());
        for copy in [false, true] {
            // Noise, then one match from before the end of its chunk until
            // after the end of the next.
            let n = lz::CHUNK - 1000;
            let mut src = noise(&mut r, n);
            while src.len() < 2 * lz::CHUNK + 10 {
                src.push(if copy { src[src.len() - n] } else { 0 });
            }
            src.extend(digits(&mut r, 50_000));
            let enc = check(&mut e, &mut d, &src, &format!("copy: {copy}")).unwrap();
            assert_eq!(enc[0] & !FIXED, 0);
            assert_eq!(enc[1], 1, "all of the noise is plain");
        }
    }

    /// Only the first chunk that may predict literals can have a start.
    #[test]
    fn starts_come_first() {
        // Three literals, which are plain and so do not care.
        let chunk = |shortest: u8, share: Option<u8>| {
            let mut c = vec![0, shortest, 0, 3, 3, 0, 0, 0];
            if let Some(share) = share {
                c[0] = FLAG_START;
                c.extend([1, share]); // the same share for all
            }
            c.extend([LOW; LANES].iter().flat_map(|x| x.to_le_bytes()));
            c.extend(b"\0abc");
            c
        };
        let (d, slow) = decoders();
        for mut d in [d, slow] {
            let mut good = |chunks: &[Vec<u8>]| {
                let mut out = vec![0; 3 * chunks.len()];
                let good = d.decode(&mut out, &chunks.concat()).is_ok();
                assert!(!good || out == b"abc".repeat(chunks.len()));
                good
            };
            assert!(good(&[chunk(1, None), chunk(2, None), chunk(2, None)]));
            assert!(good(&[chunk(1, None), chunk(2, Some(15)), chunk(3, None)]));
            assert!(!good(&[chunk(2, Some(16))]));
            assert!(!good(&[chunk(1, Some(15))]));
            assert!(!good(&[chunk(2, Some(15)), chunk(2, Some(15))]));
            assert!(!good(&[chunk(2, None), chunk(2, Some(15))]));
        }
    }

    /// Damaged blocks must not panic, and both decoders must agree on them.
    #[test]
    fn damage_is_harmless() {
        let mut r = Rng::new(11);
        let (mut e, (mut d, mut plain)) = (Encoder::new(), decoders());
        let mut seeds = Vec::new();
        for src in &corpus()[3..] {
            for n in [3000, 20_000] {
                let (src, mut enc) = (&src[..src.len().min(n)], Vec::new());
                if e.encode(&mut enc, 0, src, src.len()) {
                    seeds.push((enc, src.len()));
                }
            }
        }
        for _ in 0..20_000 {
            let (seed, n) = &seeds[r.below(seeds.len() as u32) as usize];
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                // The numbers at the front matter most.
                let far = if r.below(2) == 0 { 48 } else { src.len() };
                let at = r.below(far.min(src.len()) as u32) as usize;
                src[at] = r.next() as u8;
            }
            if r.below(4) == 0 {
                src.truncate(r.below(src.len() as u32) as usize);
            }
            let src = src.into_boxed_slice();
            let (mut a, mut b) = (vec![0; *n], vec![0; *n]);
            let result = d.decode(&mut a, &src);
            assert_eq!(result, plain.decode(&mut b, &src));
            assert!(result.is_err() || a == b);
        }
    }

    /// Whatever comes, each symbol keeps at least one count, and the first
    /// starts at 0: the decoder relies on both.
    #[test]
    fn no_symbol_loses_its_last_count() {
        let mut r = Rng::new(3);
        for round in 0..200 {
            let some = 1 + r.below(16);
            let start = std::array::from_fn(|_| (r.below(16) * r.below(2)) as u8);
            let mut counted = [divide(&start, true); 2];
            let mut bare = [divide(&start, false); 2];
            for _ in 0..2000 {
                let s = match round % 3 {
                    0 => r.below(16),
                    1 => r.below(some),
                    _ => 15 * (r.below(some) == 0) as u32,
                } as usize;
                for (rows, to) in [(&mut counted, &COUNTED[s]), (&mut bare, &BARE[s])] {
                    nudge::<5>(&mut rows[0], to);
                    nudge::<6>(&mut rows[1], to);
                }
                for f in [average(&counted), blend(&bare, r.below(32) as u8)] {
                    assert!(f[0] == 0 && f[16] == 1 << 15);
                    assert!(f.is_sorted_by(|a, b| a < b), "{f:?}");
                }
            }
        }
    }

    /// Shares turn into rows that give each symbol its part.
    #[test]
    fn rows_divide_by_shares() {
        assert_eq!(divide(&[0; 16], true), COUNTED[16]);
        assert_eq!(divide(&[0; 16], false), BARE[16]);
        assert_eq!(divide(&[7; 16], false), BARE[16]);
        for s in 0..16 {
            let mut one = [0; 16];
            one[s] = 1;
            assert_eq!(divide(&one, true), COUNTED[s]);
            assert_eq!(divide(&one, false), BARE[s]);
        }
        // Two steps are twice as much.
        let t = divide(&[15, 13, 11, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 15], false);
        let whole = ROW_SUM as i32 * 8 / (8 + 4 + 2 + 1 + 8);
        assert_eq!(t.0[1] as i32, whole);
        assert_eq!(t.0[4..], [t.0[4]; 12]);
        assert!((t.0[2] - t.0[1]).abs_diff(t.0[1] / 2) < 2);
        // Typical rows give every symbol some.
        for row in FIRST.as_flattened() {
            assert!(row.0[0] == 0 && row.0[15] < ROW_SUM);
            assert!(row.0.is_sorted_by(|a, b| a + 1 < *b), "{row:?}");
        }
    }

    /// The fast decoder reads rows without a check.
    #[test]
    fn contexts_stay_in_their_tables() {
        fn check(s: &impl Stream, n: usize, hi: [usize; 2], lo: [usize; 2], end: usize) {
            let mut ends = [[0; 2]; 2];
            for i in 0..n {
                for c in 0..=255u8 {
                    for d in [0, 15, 16, c, 240, 255] {
                        let r = s.high(i, [c, d]);
                        assert!(r[0] >= hi[0] && r[1] >= hi[1]);
                        ends[0] = [ends[0][0].max(r[0]), ends[0][1].max(r[1])];
                        for high in 0..16 {
                            let r = s.low(i, [c, d], high);
                            assert!(r[0] >= lo[0] && r[1] >= lo[1]);
                            ends[1] = [ends[1][0].max(r[0]), ends[1][1].max(r[1])];
                        }
                    }
                }
            }
            assert!(ends[0][0] < hi[1] && ends[0][1] < lo[0]);
            assert!(ends[1][0] < lo[1] && ends[1][1] < end);
        }
        let all: Vec<u8> = (0..=255).collect();
        check(&Commands, 1, CMD_HI, CMD_LO, LEN_HI[0]);
        check(&Lengths(&all), 256, LEN_HI, LEN_LO, OFF_HI[0]);
        check(&Offsets(&all), 256, OFF_HI, OFF_LO, LIT_HI[0]);
        let most = literal_high(255, 255, true);
        assert!(most[0] < LIT_HI[1] && most[1] < LIT_LO[0]);
        let most = literal_low(255, true, 15);
        assert!(most[0] < LIT_LO[1] && most[1] < ROWS);
    }
}
