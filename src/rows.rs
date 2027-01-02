//! Lazy matching over a hash table of rows, for the middle levels.
//!
//! A row holds the last positions with the same hash, newest first, each with
//! a few more bits of the hash above it. Comparing all of those at once picks
//! the positions worth a look, so a search takes one cache miss for the table
//! (two for the longest rows) however many positions it considers.

use crate::bwt::prefetch;
use crate::dict;
use crate::lz::FIRST_REPS;
use crate::lzenc::Sink;
use crate::parse::{Bytes, END};
use std::hint::select_unpredictable;

/// Positions with the same hash, newest first. The bits above a position hold
/// more of the hash.
type Row<const WAYS: usize> = [u32; WAYS];

/// The table, kept between blocks.
#[derive(Default)]
pub(crate) struct Rows(Vec<u32>);

/// Bytes that go into a hash.
const HASHED: u32 = 5;

/// How many positions the table has for blocks after the dictionary, and how it
/// starts, by the length of its rows.
const AFTER_LOG: u32 = 15;
static AFTER: [dict::Table<u32>; 4] = [const { dict::Table::new() }; 4];

/// Positions in a cache line.
const LINE: usize = 16;

/// How many positions ahead rows are asked for.
const AHEAD: usize = 8;

/// A row number, and a tag in the bits above those of positions.
#[derive(Clone, Copy, Default)]
struct Hash {
    row: u32,
    tag: u32,
}

/// A match: how good it is, its length and how far back it starts.
#[derive(Clone, Copy, Default)]
struct Found {
    score: i32,
    len: usize,
    off: usize,
}

impl Found {
    /// Becomes the match of the text at `i` with that at `p` if it is better.
    /// `cost` is what its offset takes off its score.
    ///
    /// # Safety
    /// `p <= i` and `i + 32 <= len`.
    #[inline(always)]
    unsafe fn offer(&mut self, s: Bytes, i: usize, p: usize, cost: i32) {
        // SAFETY: as the caller promises.
        let mut len = unsafe { s.common32(p, i) } as usize;
        if len == 32 {
            len += s.common(p + 32, i + 32);
        }
        let score = len as i32 * WEIGHT - cost;
        let better = (score > self.score) & (len >= MIN_LEN);
        let off = i - p;
        *self = select_unpredictable(better, Found { score, len, off }, *self);
    }
}

/// The table during one block.
struct Finder<'a, const WAYS: usize> {
    s: Bytes<'a>,
    rows: &'a mut [Row<WAYS>],
    log: u32,
    /// Bits a position takes.
    pos_bits: u32,
    /// Hashes of the positions from `next` on.
    ahead: [Hash; AHEAD],
    /// The first position not in the table yet.
    next: usize,
}

/// What a matched byte is worth in a score. That is about a literal, whose
/// bits count for a little less since what comes after may match all the same.
const WEIGHT: i32 = 16;
/// What the recent offsets take off a score.
const RECENT: [i32; 3] = [0, 4, 8];
/// How much better a match must be that starts one byte later than the best so
/// far, or two or more.
const LATER: [i32; 2] = [12, 16];

/// What a new offset takes off a score, which grows with its extra bits.
#[inline(always)]
fn far(off: usize) -> i32 {
    8 + 4 * off.ilog2() as i32
}

/// The shortest match taken.
const MIN_LEN: usize = 4;

impl<const WAYS: usize> Finder<'_, WAYS> {
    /// # Safety
    /// `i + 8 <= len`.
    #[inline(always)]
    unsafe fn hash(&self, i: usize) -> Hash {
        // SAFETY: the caller keeps the read in bounds.
        let v = unsafe { self.s.u64(i) };
        let h = (v << (64 - 8 * HASHED)).wrapping_mul(0x9E37_79B1_85EB_CA87);
        Hash {
            row: (h >> (64 - self.log)) as u32,
            // 0 marks a slot that holds nothing yet.
            tag: (((h >> 8) as u32 >> self.pos_bits).max(1)) << self.pos_bits,
        }
    }

    /// Moves to position `i`, from which the next search or insertion is.
    ///
    /// # Safety
    /// `i + AHEAD + 8 <= len`.
    #[inline(always)]
    unsafe fn jump(&mut self, i: usize) {
        self.next = i;
        for k in i..i + AHEAD {
            // SAFETY: as the caller promises.
            unsafe {
                let h = self.hash(k);
                self.ask(h);
                self.ahead[k % AHEAD] = h;
            }
        }
    }

    #[inline(always)]
    fn ask(&self, h: Hash) {
        let rows = self.rows.as_flattened();
        prefetch(rows, h.row as usize * WAYS);
        if WAYS > LINE {
            prefetch(rows, h.row as usize * WAYS + LINE);
        }
    }

    /// The hash of `next`; asks for the row of a later position.
    ///
    /// # Safety
    /// `next + AHEAD + 8 <= len`.
    #[inline(always)]
    unsafe fn step(&mut self) -> Hash {
        // SAFETY: as the caller promises.
        let h = unsafe { self.hash(self.next + AHEAD) };
        self.ask(h);
        std::mem::replace(&mut self.ahead[self.next % AHEAD], h)
    }

    /// Adds `next` to its row.
    #[inline(always)]
    unsafe fn insert(&mut self, h: Hash) {
        debug_assert!((h.row as usize) < self.rows.len());
        // SAFETY: a row number has `log` bits, and there are `1 << log` rows.
        let row = unsafe { self.rows.get_unchecked_mut(h.row as usize) };
        row.copy_within(0..WAYS - 1, 1);
        row[0] = h.tag | self.next as u32;
        self.next += 1;
    }

    /// Adds the positions before `i`.
    ///
    /// # Safety
    /// `i + AHEAD + 8 <= len`.
    #[inline(always)]
    unsafe fn catch_up(&mut self, i: usize) {
        // SAFETY: as the caller promises.
        unsafe {
            if i - self.next > 384 {
                // Long matches repeat text whose positions are known.
                for _ in 0..96 {
                    let h = self.step();
                    self.insert(h);
                }
                self.jump(i - 32);
            }
            while self.next < i {
                let h = self.step();
                self.insert(h);
            }
        }
    }

    /// The best match at `i` if it scores above `least`, or else one of
    /// length 0. The position joins the table.
    ///
    /// # Safety
    /// `i + 40 <= len`, `i >= next` and no recent offset is above `i`.
    #[inline(always)]
    unsafe fn find(&mut self, i: usize, reps: [u32; 3], least: i32) -> Found {
        let s = self.s;
        let mut best = Found {
            score: least,
            ..Found::default()
        };
        // SAFETY: as the caller promises. A row number has `log` bits.
        unsafe {
            self.catch_up(i);
            let [a, b, c] = reps.map(|r| i - r as usize);
            let v = s.u32(i);
            if (s.u32(a) == v) | (s.u32(b) == v) | (s.u32(c) == v) {
                best.offer(s, i, a, RECENT[0]);
                best.offer(s, i, b, RECENT[1]);
                best.offer(s, i, c, RECENT[2]);
            }
            let h = self.step();
            let row = self.rows.get_unchecked(h.row as usize);
            // A tag that agrees leaves a bare position.
            let mut picks = [0u32; WAYS];
            let mut same = 0u32;
            for k in 0..WAYS {
                picks[k] = row[k] ^ h.tag;
                same |= ((picks[k] >> self.pos_bits == 0) as u32) << k;
            }
            self.insert(h);
            let pick = |same: u32| picks[same.trailing_zeros() as usize & (WAYS - 1)] as usize;
            if same == 0 {
                return best;
            }
            // How long a match must be to be better, if it is no nearer than
            // the nearest. Most are not, and differ in the last four bytes of
            // that length.
            let near = far(i - pick(same));
            let least = |best: &Found| ((best.score + near) / WEIGHT + 1).max(MIN_LEN as i32);
            let mut need = least(&best) as usize;
            while i + need <= s.0.len() {
                let end = s.u32(i + need - 4);
                // The next one that is worth a full comparison.
                let p = loop {
                    if same == 0 {
                        return best;
                    }
                    let p = pick(same);
                    same &= same - 1;
                    if s.u32(p + need - 4) == end {
                        break p;
                    }
                };
                best.offer(s, i, p, far(i - p));
                need = least(&best) as usize;
            }
        }
        best
    }
}

impl Rows {
    /// Parses a block with rows of `WAYS` positions, `1 << log` of them. A
    /// match gives way to a better one that starts up to `lazy` bytes later.
    #[inline(always)]
    pub(crate) fn run<const WAYS: usize>(&mut self, out: &mut Sink, log: u32, lazy: usize) {
        const { assert!(WAYS.is_power_of_two() && WAYS <= 32) };
        debug_assert!(lazy < MIN_LEN);
        let s = Bytes(out.src);
        let n = s.0.len();
        // Room after the last search for the lazy steps, the hashes read
        // ahead and the vectors compared.
        let limit = n.saturating_sub(END + AHEAD + 40);
        // Every recent offset is valid from here on.
        let from = out.at();
        let mut i = from.max(FIRST_REPS[2] as usize);
        if i >= limit {
            return;
        }
        let pos_bits = match from {
            0 => usize::BITS - (n - 1).leading_zeros(),
            _ => usize::BITS - (dict::LEN + dict::MOST - 1).leading_zeros(),
        };
        // Fewer rows for a short block, so that clearing them stays cheap.
        let most = if from > 0 { AFTER_LOG } else { pos_bits };
        let log = log.min(most.saturating_sub(WAYS.ilog2()).max(4));
        // Rows start where cache lines do.
        let len = WAYS << log;
        if from == 0 {
            self.0.clear();
        }
        self.0.resize(len + LINE, 0);
        let start = self.0.as_ptr().align_offset(4 * LINE).min(LINE);
        let table = &mut self.0[start..][..len];
        if from > 0 {
            table.copy_from_slice(AFTER[WAYS.ilog2() as usize - 2].get(|text| {
                let mut table = vec![0; len];
                let mut f = Finder::<WAYS> {
                    s: Bytes(text),
                    rows: table.as_chunks_mut().0,
                    log,
                    pos_bits,
                    ahead: Default::default(),
                    next: 0,
                };
                for i in 0..text.len() - 8 {
                    // SAFETY: there are 8 bytes at `i`.
                    unsafe { f.insert(f.hash(i)) };
                }
                table
            }));
        }
        let mut f = Finder::<WAYS> {
            s,
            rows: table.as_chunks_mut().0,
            log,
            pos_bits,
            ahead: Default::default(),
            next: 0,
        };
        // SAFETY: positions stay under `limit` plus the lazy steps, which
        // leaves more room than any read or hash ahead of them takes. Every
        // match is at least MIN_LEN long, more than the lazy steps, so the
        // next search is past all positions in the table.
        unsafe {
            f.jump(from);
            while i < limit {
                let reps = out.reps();
                let mut best = f.find(i, reps, 0);
                if best.len == 0 {
                    // The longer nothing is found, the faster it goes.
                    i += 1 + ((i - out.at()) >> 8);
                    continue;
                }
                let mut at = i;
                let mut j = i;
                // Each that is better may lead to one more, up to the last.
                while j < at + lazy && j < limit + lazy {
                    j += 1;
                    let later = f.find(j, reps, best.score + LATER[(j > at + 1) as usize]);
                    if later.len > 0 {
                        best = later;
                        at = j;
                    }
                }
                let back = s.common_before(at, best.off, out.at());
                out.seq(at - back, best.len + back, best.off as u32);
                i = at + best.len;
                // Matches often resume at the second offset right away.
                while i < limit {
                    let r = out.reps()[1] as usize;
                    if s.u32(i) != s.u32(i - r) {
                        break;
                    }
                    let len = 4 + s.common(i + 4 - r, i + 4);
                    out.seq_second(i, len);
                    i += len;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testrng::Rng;
    use crate::{Options, compress, decompress};

    /// Each match at the end of a block gives way to a better one a little
    /// later. However many do, none may be looked for where there is no more
    /// room to compare, or end in the block after.
    #[test]
    fn better_matches_stop_before_the_end() {
        const BLOCK: usize = 1 << 16;
        let lens = [
            5, 6, 7, 8, 9, 10, 11, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30, 32,
        ];
        let mut r = Rng::new(3);
        for left in 60..72 {
            // The last bytes of the block and one more, all of which but the
            // first few occur before, in pieces that get longer and nearer.
            let end: Vec<u8> = (0..left + 1).map(|_| 1 + r.below(255) as u8).collect();
            let mut src = vec![0; BLOCK - left];
            let mut to = src.len() - 1;
            for (k, len) in lens.into_iter().enumerate().rev() {
                let piece = &end[2 * k..(2 * k + len).min(left + 1)];
                let from = (to - piece.len()).min(src.len() + 2 * k - (1 << 15 >> k.min(8)) - 40);
                src[from..from + piece.len()].copy_from_slice(piece);
                to = from - 1;
            }
            src.extend(&end);
            for level in 4..=7 {
                let opt = Options {
                    level,
                    block_log: 16,
                    threads: 1,
                    ..Options::default()
                };
                for src in [&src[..], &src[..BLOCK]] {
                    let frame = compress(src, &opt);
                    assert!(decompress(&frame, &opt).as_deref() == Ok(src));
                }
            }
        }
    }
}
