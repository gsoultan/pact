//! Match finders and parsers for the LZ engine, one style per level.

use crate::lz::CHUNK;
use crate::lzenc::{Sink, Style};
use crate::optimal::Optimal;
use crate::rows::Rows;

/// How a level looks for matches.
#[derive(Clone, Copy)]
enum Plan {
    /// Greedy, a table of `1 << log` positions, offsets below 64 KiB. One
    /// more byte is skipped at a time for every `skip` without a match.
    Near { log: u32, skip: usize },
    /// The same at any offset.
    Fast { log: u32, skip: usize },
    /// Greedy with two tables: 8-byte hashes for long matches and 5-byte ones
    /// for short.
    Double { long: u32, short: u32 },
    /// Lazy, a table of `1 << log` rows of 4, 8, 16 or 32 positions.
    Lazy { ways: u32, log: u32, lazy: usize },
    /// Optimal, with every match there is.
    Optimal { passes: u32, thorough: bool },
}

/// The strongest level of this engine.
pub(crate) const MAX_LEVEL: u32 = 9;

/// Each level's plan and default block size, as a power of two.
#[rustfmt::skip]
const PLANS: [(Plan, u32); MAX_LEVEL as usize] = [
    (Plan::Near { log: 14, skip: 32 }, 22),
    (Plan::Fast { log: 16, skip: 64 }, 22),
    (Plan::Double { long: 17, short: 16 }, 22),
    (Plan::Lazy { ways: 4, log: 16, lazy: 1 }, 22),
    (Plan::Lazy { ways: 8, log: 17, lazy: 1 }, 23),
    (Plan::Lazy { ways: 16, log: 16, lazy: 1 }, 23),
    (Plan::Lazy { ways: 32, log: 16, lazy: 2 }, 24),
    (Plan::Optimal { passes: 1, thorough: false }, 24),
    (Plan::Optimal { passes: 2, thorough: true }, 25),
];

/// The block size a level uses unless told otherwise, as a power of two.
pub(crate) fn block_log(level: u32) -> u32 {
    PLANS[level.clamp(1, MAX_LEVEL) as usize - 1].1
}

/// How a level writes its chunks.
pub(crate) fn style(level: u32) -> Style {
    Style {
        chunk: CHUNK,
        min_gain: 6,
        delta: level >= 3,
        raw: level == 1,
    }
}

pub(crate) struct Parser {
    plan: Plan,
    near: Vec<u16>,
    long: Vec<u32>,
    short: Vec<u32>,
    rows: Rows,
    optimal: Optimal,
}

/// The input, read without bounds checks. Parsers keep every position at
/// least [`END`] bytes from the end, and candidates come before positions.
#[derive(Clone, Copy)]
pub(crate) struct Bytes<'a>(pub(crate) &'a [u8]);

/// Parsers look for matches only this far from the end of the block.
pub(crate) const END: usize = 16;

impl Bytes<'_> {
    /// # Safety
    /// `i + 4 <= len`.
    #[inline(always)]
    pub(crate) unsafe fn u32(self, i: usize) -> u32 {
        debug_assert!(i + 4 <= self.0.len());
        // SAFETY: the caller keeps the read in bounds.
        u32::from_le(unsafe { self.0.as_ptr().add(i).cast::<u32>().read_unaligned() })
    }

    /// # Safety
    /// `i + 8 <= len`.
    #[inline(always)]
    pub(crate) unsafe fn u64(self, i: usize) -> u64 {
        debug_assert!(i + 8 <= self.0.len());
        // SAFETY: the caller keeps the read in bounds.
        u64::from_le(unsafe { self.0.as_ptr().add(i).cast::<u64>().read_unaligned() })
    }

    /// Counts equal bytes at `a` and `b`, where `a < b <= len`.
    #[inline(always)]
    pub(crate) fn common(self, a: usize, b: usize) -> usize {
        debug_assert!(a < b && b <= self.0.len());
        let end = self.0.len();
        let mut n = 0;
        // Whole vectors first: most matches end in the first one, without a
        // branch that depends on where.
        while b + n + 32 <= end {
            // SAFETY: `b + n + 32 <= len` was just checked, and `a < b`.
            let (x, y) = unsafe {
                let p = self.0.as_ptr().add(n);
                (
                    p.add(a).cast::<[u8; 32]>().read_unaligned(),
                    p.add(b).cast::<[u8; 32]>().read_unaligned(),
                )
            };
            let mut same = 0u32;
            for i in 0..32 {
                same |= ((x[i] == y[i]) as u32) << i;
            }
            if same != u32::MAX {
                return n + same.trailing_ones() as usize;
            }
            n += 32;
        }
        while b + n < end && self.0[a + n] == self.0[b + n] {
            n += 1;
        }
        n
    }

    /// Counts equal bytes at `a` and `b` up to 32.
    ///
    /// # Safety
    /// `a <= b` and `b + 32 <= len`.
    #[inline(always)]
    pub(crate) unsafe fn common32(self, a: usize, b: usize) -> u32 {
        debug_assert!(a <= b && b + 32 <= self.0.len());
        // SAFETY: the caller keeps both reads in bounds.
        let (x, y) = unsafe {
            let p = self.0.as_ptr();
            (
                p.add(a).cast::<[u8; 32]>().read_unaligned(),
                p.add(b).cast::<[u8; 32]>().read_unaligned(),
            )
        };
        let mut same = 0u32;
        for i in 0..32 {
            same |= ((x[i] == y[i]) as u32) << i;
        }
        same.trailing_ones()
    }

    /// How many bytes before `i` equal those before `i - off`, looking no
    /// further back than `from`.
    #[inline(always)]
    pub(crate) fn common_before(self, i: usize, off: usize, from: usize) -> usize {
        let max = (i - from).min(i - off);
        if i - off >= 8 {
            // SAFETY: both reads are at or after 0 and before `i`.
            let x = unsafe { self.u64(i - 8) ^ self.u64(i - off - 8) };
            if x != 0 || max <= 8 {
                return max.min((x.leading_zeros() >> 3) as usize);
            }
        }
        let mut n = 0;
        while n < max && self.0[i - n - 1] == self.0[i - off - n - 1] {
            n += 1;
        }
        n
    }
}

/// A hash: the table slot, and a tag that sits above the position in it.
#[derive(Clone, Copy)]
struct Hash {
    slot: usize,
    tag: u32,
}

/// Table entries hold a position in the low bits and part of the hash above
/// it, so most useless candidates are refused without touching their text.
const POS_BITS: u32 = 26;
const TAG_BITS: u32 = 32 - POS_BITS;

/// Hashes the low `BYTES` bytes of `v` for a table of `1 << log` slots. Small
/// tables do without the tag: their candidates are close and in cache.
#[inline(always)]
fn hash<const BYTES: u32, const TAG: bool>(v: u64, log: u32) -> Hash {
    let h = (v << (64 - 8 * BYTES)).wrapping_mul(0x9E37_79B1_85EB_CA87) >> (64 - log - TAG_BITS);
    Hash {
        slot: (h >> TAG_BITS) as usize,
        tag: if TAG { (h as u32) << POS_BITS } else { 0 },
    }
}

/// A table of positions by hash.
struct Table<'a>(&'a mut [u32]);

/// What a table held for a hash: a position if `found()`.
#[derive(Clone, Copy)]
struct Entry(u32);

impl Entry {
    #[inline(always)]
    fn found(self) -> bool {
        self.0 >> POS_BITS == 0
    }
    #[inline(always)]
    fn pos(self) -> usize {
        self.0 as usize
    }
}

impl Table<'_> {
    /// Puts `pos` under `h` and returns what was there.
    ///
    /// # Safety
    /// `h` must be a hash for a table of this size.
    #[inline(always)]
    unsafe fn swap(&mut self, h: Hash, pos: usize) -> Entry {
        debug_assert!(h.slot < self.0.len());
        // SAFETY: the caller keeps the slot in bounds.
        let e = unsafe { self.0.get_unchecked_mut(h.slot) };
        Entry(std::mem::replace(e, h.tag | pos as u32) ^ h.tag)
    }

    /// # Safety
    /// As for `swap`.
    #[inline(always)]
    unsafe fn get(&self, h: Hash) -> Entry {
        debug_assert!(h.slot < self.0.len());
        // SAFETY: the caller keeps the slot in bounds.
        Entry(unsafe { *self.0.get_unchecked(h.slot) } ^ h.tag)
    }
}

/// Clears `t` to `1 << log` zeros without giving up its memory, and shrinks
/// `log` for short inputs so that clearing stays cheap.
fn fresh(t: &mut Vec<u32>, log: u32, len: usize) -> (u32, Table<'_>) {
    let log = log.min((usize::BITS - len.leading_zeros()).max(10));
    t.clear();
    t.resize(1 << log, 0);
    (log, Table(t))
}

impl Parser {
    pub(crate) fn new(level: u32) -> Self {
        Parser {
            plan: PLANS[level.clamp(1, MAX_LEVEL) as usize - 1].0,
            near: Vec::new(),
            long: Vec::new(),
            short: Vec::new(),
            rows: Rows::default(),
            optimal: Optimal::default(),
        }
    }

    #[inline(always)]
    pub(crate) fn run(&mut self, out: &mut Sink) {
        if out.src.len() < 64 {
            return;
        }
        match self.plan {
            Plan::Near { log, skip } => self.near(out, log, skip),
            Plan::Fast { log, skip } => self.fast(out, log, skip),
            Plan::Double { long, short } => self.double(out, long, short),
            Plan::Lazy { ways, log, lazy } => match ways {
                4 => self.rows.run::<4>(out, log, lazy),
                8 => self.rows.run::<8>(out, log, lazy),
                16 => self.rows.run::<16>(out, log, lazy),
                _ => self.rows.run::<32>(out, log, lazy),
            },
            Plan::Optimal { passes, thorough } => self.optimal.run(out, passes, thorough),
        }
    }

    /// Greedy, one candidate per position. The next position's table entry is
    /// fetched while this one is compared.
    #[inline(always)]
    fn fast(&mut self, out: &mut Sink, log: u32, skip: usize) {
        let (log, mut t) = fresh(&mut self.long, log, out.src.len());
        // SAFETY: every hash has `log` bits.
        greedy(out, skip, |i, v| unsafe {
            let h = hash::<8, true>(v, log);
            let e = t.swap(h, i);
            std::hint::select_unpredictable(e.found(), i.wrapping_sub(e.pos()), 0)
        });
    }

    /// The same with offsets below 65536 only, which lets the table be small
    /// enough for the first-level cache.
    #[inline(always)]
    fn near(&mut self, out: &mut Sink, log: u32, skip: usize) {
        self.near.clear();
        self.near.resize(1 << log, 0);
        let t = &mut self.near[..];
        greedy(out, skip, |i, v| {
            let h = hash::<7, false>(v, log).slot;
            debug_assert!(h < t.len());
            // SAFETY: every hash has `log` bits.
            let e = unsafe { t.get_unchecked_mut(h) };
            (i as u16).wrapping_sub(std::mem::replace(e, i as u16)) as usize
        });
    }

    /// Greedy with two tables: a long match wins, else a short one unless a
    /// long one starts a byte later.
    #[inline(always)]
    fn double(&mut self, out: &mut Sink, long: u32, short: u32) {
        let s = Bytes(out.src);
        let (ll, mut tl) = fresh(&mut self.long, long, s.0.len());
        let (sl, mut ts) = fresh(&mut self.short, short, s.0.len());
        let limit = s.0.len() - END;
        let mut i = 1usize;
        // SAFETY: as for `fast`.
        unsafe {
            'outer: loop {
                let rep = out.reps()[0] as usize;
                let mut step = 1;
                let mut next_step = i + 256;
                if i + 1 + 8 >= limit {
                    break;
                }
                let mut v = s.u64(i);
                let mut hl = hash::<8, true>(v, ll);
                let mut cl = tl.get(hl);
                let (at, ml, off) = loop {
                    let j = i + step;
                    if j + 8 >= limit {
                        break 'outer;
                    }
                    let hs = hash::<5, true>(v, sl);
                    let cs = ts.swap(hs, i);
                    tl.swap(hl, i);
                    if i + 1 >= rep && s.u32(i + 1 - rep) == (v >> 8) as u32 {
                        let at = i + 1;
                        break (at, 4 + s.common(at + 4 - rep, at + 4), rep);
                    }
                    let w = s.u64(j);
                    let hj = hash::<8, true>(w, ll);
                    if cl.found() && s.u64(cl.pos()) == v {
                        let cl = cl.pos();
                        break (i, 8 + s.common(cl + 8, i + 8), i - cl);
                    }
                    let cj = tl.get(hj);
                    if cs.found() && s.u32(cs.pos()) == v as u32 {
                        let cs = cs.pos();
                        let ml = 4 + s.common(cs + 4, i + 4);
                        // `cj` may be `i` itself: it was read after the swap.
                        if cj.found() && s.u64(cj.pos()) == w {
                            let cj = cj.pos();
                            let lj = 8 + s.common(cj + 8, j + 8);
                            if lj > ml {
                                tl.swap(hj, j);
                                break (j, lj, j - cj);
                            }
                        }
                        break (i, ml, i - cs);
                    }
                    if j >= next_step {
                        step += 1;
                        next_step += 256;
                    }
                    i = j;
                    v = w;
                    hl = hj;
                    cl = cj;
                };
                let back = s.common_before(at, off, out.at());
                i = at - back;
                let ml = ml + back;
                out.seq(i, ml, off as u32);
                let start = i;
                i += ml;
                if i + 8 >= limit {
                    break;
                }
                for k in [start + 2, i - 2] {
                    let v = s.u64(k);
                    tl.swap(hash::<8, true>(v, ll), k);
                    ts.swap(hash::<5, true>(v, sl), k);
                }
                let v = s.u64(i - 1);
                ts.swap(hash::<5, true>(v, sl), i - 1);
                loop {
                    let r = out.reps()[1] as usize;
                    if i < r || s.u32(i) != s.u32(i - r) {
                        break;
                    }
                    let ml = 4 + s.common(i + 4 - r, i + 4);
                    let v = s.u64(i);
                    tl.swap(hash::<8, true>(v, ll), i);
                    ts.swap(hash::<5, true>(v, sl), i);
                    out.seq_second(i, ml);
                    i += ml;
                    if i + 8 >= limit {
                        break 'outer;
                    }
                }
            }
        }
    }
}

/// Greedy parsing with one candidate per position. `look(i, v)` returns how
/// far back the candidate for position `i`, where `v` is the text, starts: at
/// most `i`, or 0 if there is none. It also puts `i` in its table.
#[inline(always)]
fn greedy(out: &mut Sink, skip: usize, mut look: impl FnMut(usize, u64) -> usize) {
    let s = Bytes(out.src);
    let limit = s.0.len() - END;
    // From here on the first recent offsets are valid.
    let mut i = 8usize;
    // SAFETY: every read below is at a position under `limit` plus at most 8,
    // or at most `i` before one.
    unsafe {
        'outer: loop {
            let rep = out.reps()[0] as usize;
            let mut step = 1;
            let mut next_step = i + skip;
            let (at, off) = loop {
                if i + step + 8 >= limit {
                    break 'outer;
                }
                let v = s.u64(i);
                let off = look(i, v);
                // The last offset one byte on is cheap and often right. One
                // branch for both: which of them hits is hard to predict,
                // whether any does is easier.
                let again = s.u32(i + 1 - rep) == (v >> 8) as u32;
                if again | (off != 0) {
                    let off = std::hint::select_unpredictable(again, rep, off);
                    let at = i + again as usize;
                    if s.u32(at - off) == s.u32(at) {
                        break (at, off);
                    }
                }
                if i >= next_step {
                    step += 1;
                    next_step += skip;
                }
                i += step;
            };
            let back = s.common_before(at, off, out.at());
            let ml = 4 + s.common(at + 4 - off, at + 4) + back;
            i = at - back;
            out.seq(i, ml, off as u32);
            i += ml;
            if i + 8 >= limit {
                break;
            }
            look(i - 2, s.u64(i - 2));
            // Matches often resume at the second offset right away.
            loop {
                let r = out.reps()[1] as usize;
                if s.u32(i) != s.u32(i - r) {
                    break;
                }
                let ml = 4 + s.common(i + 4 - r, i + 4);
                look(i, s.u64(i));
                out.seq_second(i, ml);
                i += ml;
                if i + 8 >= limit {
                    break 'outer;
                }
            }
        }
    }
}
