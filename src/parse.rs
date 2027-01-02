//! Match finders and parsers for the LZ engine, one style per level from 2 to 8.

use crate::dict;
use crate::fast::Fast;
use crate::lz::{MAX_LITS, MAX_SEQS};
use crate::lzenc::{Sink, Style};
use crate::optimal::Optimal;
use crate::rows::Rows;

/// How a level looks for matches.
#[derive(Clone, Copy)]
enum Plan {
    /// Greedy at any offset; see `fast`.
    Fast,
    /// Greedy with two tables: 8-byte hashes for long matches and 5-byte ones
    /// for short.
    Double { long: u32, short: u32 },
    /// Lazy, a table of `1 << log` rows of 4, 8, 16 or 32 positions.
    Lazy { ways: u32, log: u32, lazy: usize },
    /// Optimal, with every match there is; see `optimal`.
    Optimal,
}

/// The weakest and strongest level planned here. Level 1 has an encoder of
/// its own, `near`.
const MIN_LEVEL: u32 = 2;
pub(crate) const MAX_LEVEL: u32 = 8;

/// Each level's plan and default block size, as a power of two.
#[rustfmt::skip]
const PLANS: [(Plan, u32); (MAX_LEVEL - MIN_LEVEL + 1) as usize] = [
    (Plan::Fast, 22),
    (Plan::Double { long: 17, short: 15 }, 22),
    (Plan::Lazy { ways: 4, log: 16, lazy: 1 }, 22),
    (Plan::Lazy { ways: 8, log: 17, lazy: 2 }, 23),
    (Plan::Lazy { ways: 16, log: 16, lazy: 2 }, 24),
    (Plan::Lazy { ways: 32, log: 17, lazy: 2 }, 24),
    (Plan::Optimal, 26),
];

fn plan(level: u32) -> (Plan, u32) {
    PLANS[(level.clamp(MIN_LEVEL, MAX_LEVEL) - MIN_LEVEL) as usize]
}

/// The block size a level uses unless told otherwise, as a power of two. The
/// levels below these have the same as the first.
pub(crate) fn block_log(level: u32) -> u32 {
    plan(level).1
}

/// The most sequences in a chunk of the slower levels. Few chunks have more, and
/// then two are as good as one.
const SEQS: usize = MAX_SEQS / 8 * 3;

/// How a level writes its chunks.
pub(crate) fn style(level: u32) -> Style {
    Style {
        lits: if level <= 3 { MAX_LITS / 2 } else { MAX_LITS },
        seqs: if level <= 3 { MAX_SEQS / 2 } else { SEQS },
        min_gain: 6,
        delta: level >= 3,
        quick: level == 2,
        split: level >= 4,
        after: level >= 6,
        high: level == MAX_LEVEL,
    }
}

pub(crate) struct Parser {
    plan: Plan,
    fast: Fast,
    long: Vec<u32>,
    short: Vec<u32>,
    rows: Rows,
    optimal: Optimal,
    /// For blocks that follow each other: as a power of two, how far back a block
    /// may refer. The tables then outlast a block.
    linked: Option<u32>,
}

/// The input, read without bounds checks. Parsers keep every position at
/// least [`END`] bytes from the end, and candidates come before positions.
#[derive(Clone, Copy)]
pub(crate) struct Bytes<'a>(pub(crate) &'a [u8]);

/// Parsers look for matches only this far from the end of the block.
pub(crate) const END: usize = 16;
/// Where there are so many bytes after the block, some look as far as it goes.
pub(crate) const ROOM: usize = 64;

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

    /// Counts equal bytes at `a` and `b`, where `a < b` and `b + most <= len`, up to
    /// `most`. The first `known` are.
    #[inline(always)]
    pub(crate) fn common_up_to(self, a: usize, b: usize, known: usize, most: usize) -> usize {
        debug_assert!(a < b && known <= most && b + most <= self.0.len());
        let mut n = known;
        while n + 8 <= most {
            // SAFETY: there are eight bytes before `b + most`, and `a < b`.
            let x = unsafe { self.u64(a + n) ^ self.u64(b + n) };
            if x != 0 {
                return n + (x.trailing_zeros() >> 3) as usize;
            }
            n += 8;
        }
        while n < most && self.0[a + n] == self.0[b + n] {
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

/// Hashes the low `BYTES` bytes of `v` for a table of `1 << log` slots.
#[inline(always)]
fn hash<const BYTES: u32>(v: u64, log: u32) -> Hash {
    let h = (v << (64 - 8 * BYTES)).wrapping_mul(0x9E37_79B1_85EB_CA87) >> (64 - log - TAG_BITS);
    Hash {
        slot: (h >> TAG_BITS) as usize,
        tag: (h as u32) << POS_BITS,
    }
}

/// A table entry, a position in the low `bits` and a tag, after the text moved by
/// `by`. Positions that are gone become 0, without a tag.
#[inline(always)]
pub(crate) fn slid(e: u32, by: u32, bits: u32) -> u32 {
    let pos = e & ((1 << bits) - 1);
    if pos > by { e - by } else { 0 }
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
    let log = log.min((usize::BITS - (len - 1).leading_zeros()).max(10));
    t.clear();
    t.resize(1 << log, 0);
    (log, Table(t))
}

/// Tables of these sizes for blocks after the dictionary, and how they start.
const AFTER_LOG: [u32; 2] = [14, 13];
static AFTER: [dict::Table<u32>; 2] = [dict::Table::new(), dict::Table::new()];

/// Makes `t` what it is after the dictionary. `BYTES` go into its hashes.
fn after<const BYTES: u32>(t: &mut Vec<u32>, k: usize) -> (u32, Table<'_>) {
    let log = AFTER_LOG[k];
    t.clear();
    t.extend_from_slice(AFTER[k].get(|text| {
        let mut slots = vec![0; 1 << log];
        for i in 1..text.len() - 8 {
            // SAFETY: there are 8 bytes at `i`, and the hash is for this size.
            unsafe { Table(&mut slots).swap(hash::<BYTES>(Bytes(text).u64(i), log), i) };
        }
        slots
    }));
    (log, Table(t))
}

impl Parser {
    pub(crate) fn new(level: u32) -> Self {
        Parser {
            plan: plan(level).0,
            fast: Fast::new(),
            long: Vec::new(),
            short: Vec::new(),
            rows: Rows::default(),
            optimal: Optimal::default(),
            linked: None,
        }
    }

    /// Gets ready for blocks that follow each other, the first of which comes
    /// after the dictionary, or starts over with those.
    pub(crate) fn link(&mut self, log: u32) {
        self.linked = Some(log);
        match self.plan {
            Plan::Fast => self.fast.link(log),
            Plan::Double { long, short } => {
                let tables = [(&mut self.long, long), (&mut self.short, short)];
                for (t, log) in tables.map(|(t, most)| (t, most.min(log))) {
                    t.clear();
                    t.resize(1 << log, 0);
                }
                self.add(Bytes(dict::text()), 1, dict::LEN - 8);
            }
            Plan::Lazy {
                ways, log: most, ..
            } => {
                self.rows.link(most.min(log - ways.ilog2()), ways, log + 1);
            }
            Plan::Optimal => self.optimal.link(log, 32),
        }
    }

    /// What was at `by` in the text before is at its start now.
    pub(crate) fn slide(&mut self, by: usize) {
        match self.plan {
            Plan::Fast => self.fast.slide(by),
            Plan::Double { .. } => {
                for e in self.long.iter_mut().chain(&mut self.short) {
                    *e = slid(*e, by as u32, POS_BITS);
                }
            }
            Plan::Lazy { .. } => self.rows.slide(by),
            Plan::Optimal => self.optimal.slide(by),
        }
    }

    /// Adds `from..to` to the tables of `double`.
    fn add(&mut self, s: Bytes, from: usize, to: usize) {
        let (ll, sl) = (self.long.len().ilog2(), self.short.len().ilog2());
        for i in from..to.min(s.0.len().saturating_sub(7)) {
            // SAFETY: there are 8 bytes at `i`, and the hashes are for these
            // tables.
            unsafe {
                let v = s.u64(i);
                Table(&mut self.long).swap(hash::<8>(v, ll), i);
                Table(&mut self.short).swap(hash::<5>(v, sl), i);
            }
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast = self.fast.plain();
        self
    }

    #[inline(always)]
    pub(crate) fn run(&mut self, out: &mut Sink) {
        if out.src.len() < 64 {
            return;
        }
        match self.plan {
            Plan::Fast => self.fast.run(out),
            Plan::Double { long, short } => self.double(out, long, short),
            Plan::Lazy { ways, log, lazy } => match ways {
                4 => self.rows.run::<4>(out, log, lazy),
                8 => self.rows.run::<8>(out, log, lazy),
                16 => self.rows.run::<16>(out, log, lazy),
                _ => self.rows.run::<32>(out, log, lazy),
            },
            Plan::Optimal => self.optimal.run(out),
        }
    }

    /// Greedy with two tables: a long match wins, then a short one that is not
    /// too far away for its length. Either gives way to a long match that
    /// starts a byte later and goes on for longer.
    #[inline(always)]
    fn double(&mut self, out: &mut Sink, long: u32, short: u32) {
        let (s, n) = (Bytes(out.text), out.src.len());
        let from = out.at();
        let linked = self.linked.is_some();
        if linked {
            // The last positions of the block before, whose hashes took in what
            // was after it.
            self.add(s, from - 8, from);
        }
        let ((ll, mut tl), (sl, mut ts)) = if linked {
            (
                (self.long.len().ilog2(), Table(&mut self.long)),
                (self.short.len().ilog2(), Table(&mut self.short)),
            )
        } else if from > 0 {
            (
                after::<8>(&mut self.long, 0),
                after::<5>(&mut self.short, 1),
            )
        } else {
            (
                fresh(&mut self.long, long, s.0.len()),
                fresh(&mut self.short, short, s.0.len()),
            )
        };
        // With room after the block, the last match starts 4 bytes before its end.
        // One that goes on after that is cut.
        let limit = if s.0.len() > n { n + 5 } else { n - END };
        let mut i = from.max(1);
        // SAFETY: every read below is at a position under `limit` plus at most
        // 8, or at most the position before one, and every hash is for the
        // table it is used with.
        unsafe {
            'outer: loop {
                let rep = out.reps()[0] as usize;
                let mut step = 1;
                let mut next_step = i + 256;
                if i + 1 + 8 >= limit {
                    break;
                }
                let mut v = s.u64(i);
                let mut hl = hash::<8>(v, ll);
                let mut cl = tl.get(hl);
                let (at, ml, off) = loop {
                    let j = i + step;
                    if j + 8 >= limit {
                        break 'outer;
                    }
                    let hs = hash::<5>(v, sl);
                    let cs = ts.swap(hs, i);
                    tl.swap(hl, i);
                    if i + 1 >= rep && s.u32(i + 1 - rep) == (v >> 8) as u32 {
                        let at = i + 1;
                        break (at, 4 + s.common(at + 4 - rep, at + 4), rep);
                    }
                    let w = s.u64(j);
                    let hj = hash::<8>(w, ll);
                    if cl.found() && s.u64(cl.pos()) == v {
                        let cl = cl.pos();
                        let ml = 8 + s.common(cl + 8, i + 8);
                        // The match a byte later may go further.
                        let j = i + 1;
                        let w = s.u64(j);
                        let hj = hash::<8>(w, ll);
                        let cj = tl.get(hj);
                        if cj.found() && s.u64(cj.pos()) == w {
                            let cj = cj.pos();
                            let lj = 8 + s.common(cj + 8, j + 8);
                            if lj > ml {
                                tl.swap(hj, j);
                                break (j, lj, j - cj);
                            }
                        }
                        break (i, ml, i - cl);
                    }
                    let cj = tl.get(hj);
                    if cs.found() && s.u32(cs.pos()) == v as u32 {
                        let cs = cs.pos();
                        let ml = 4 + s.common(cs + 4, i + 4);
                        // A short match from far away takes more than its
                        // literals would.
                        if 4 * ml as u32 > 4 + (i - cs).ilog2() {
                            // `cj` may be `i` itself: it was read after the
                            // swap.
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
                let ml = ml.min(n - at) + back;
                out.seq(i, ml, off as u32);
                let start = i;
                i += ml;
                if i + 8 >= limit {
                    break;
                }
                for k in [start + 2, i - 2] {
                    let v = s.u64(k);
                    tl.swap(hash::<8>(v, ll), k);
                    ts.swap(hash::<5>(v, sl), k);
                }
                let v = s.u64(i - 1);
                ts.swap(hash::<5>(v, sl), i - 1);
                loop {
                    let r = out.reps()[1] as usize;
                    if i < r || s.u32(i) != s.u32(i - r) {
                        break;
                    }
                    let ml = (4 + s.common(i + 4 - r, i + 4)).min(n - i);
                    let v = s.u64(i);
                    tl.swap(hash::<8>(v, ll), i);
                    ts.swap(hash::<5>(v, sl), i);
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
