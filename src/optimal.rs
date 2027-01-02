//! Optimal parsing, for level 8.
//!
//! The block is parsed a chunk at a time. Knowing all matches at every
//! position and what each symbol costs, the cheapest way to write the text up
//! to each position follows from the cheapest ways to earlier ones. Costs
//! come from the parse before, so each pass over a chunk improves on the last.
//!
//! Which offsets are recent depends on the way taken, so the cheapest way to a
//! position is not always the start of the cheapest way on. The cheapest that
//! leaves another offset in front is kept as well, and goes on with literals and
//! recent offsets only.

use crate::dict;
use crate::learnt::{self, CLASS, CLASSES};
use crate::lz::*;
use crate::lzenc::Sink;
use crate::parse::Bytes;
use crate::suffix::{Finder, MAX_LEN, Match};
use crate::tree::Tree;

/// Positions searched for matches of every length. Before those, only the
/// last place with the same few bytes is known.
const WINDOW: usize = (6 << 20) >> (2 * SMALLER);
/// Inside matches from this length on only the recent offsets are tried.
const NICE: usize = 256;
/// A longer match than [`MAX_LEN`] can also end that many bytes early, less
/// one: with at least [`NICE`] bytes, and with fewer.
const LAST: usize = 64;
const FEW: usize = 8;
/// What another match may cost at most to be tried inside a long one, over
/// what that costs in full.
const NEW_START: u32 = 30 << 8;
/// How much dearer the second way to a position may be than the first.
const APART: u32 = 12 << 8;
/// How often a chunk is parsed.
const PASSES: u32 = 2;
/// How many positions with the same [`MAX_LEN`] bytes are compared to find
/// the longest match.
const OLDER: usize = 4;
/// Most matches a position can have: one of each length.
const MOST: usize = MAX_LEN as usize + 1;
/// Lengths with a price of their own, rounded up to whole vectors.
const LENS: usize = MAX_LEN as usize + 1;
const STEP: usize = 8;

/// How much dearer new offsets are in the first pass over a chunk, in 1/256 of a
/// bit. Prices that come from a parse with many short matches make those cheap
/// and the literals they stand for dear, so the next parse has many too. In text
/// with random parts, such as hashes in JSON, that costs 5%.
const WARY: u32 = 8 << 8;
/// What new offsets always cost extra: where a match saves next to nothing,
/// literals are faster to decode.
const SHY: u32 = 1 << 7;

/// A sequence of the parse.
#[derive(Clone, Copy, Default)]
struct Seq {
    pos: u32,
    len: u32,
    off: u32,
}

#[derive(Default)]
pub(crate) struct Optimal {
    finder: Finder,
    /// This one is for blocks that follow each other.
    tree: Option<Tree>,
    /// The matches in the chunk, and where those of each position end.
    matches: Vec<Match>,
    ends: Vec<u32>,
    path: Path,
    seqs: Vec<Seq>,
    counts: Counts,
    prices: Prices,
}

/// What to parse: `from..to` of `s`, after `reps`.
struct Part<'a> {
    s: &'a [u8],
    from: usize,
    to: usize,
    reps: [u32; 3],
}

/// The ways found to each position of the chunk.
#[derive(Default)]
struct Path {
    /// The cheapest match that ends at each, and the cheapest that has another
    /// offset. The lowest bit of a cost says which way to its start the match
    /// goes on from. A match of length 0 stands for an item of `longs`.
    cost: [Vec<u32>; 2],
    last: [Vec<Match>; 2],
    /// Matches longer than [`MAX_LEN`].
    longs: Vec<Long>,
    /// How the two ways to each position end, two bits for each: 0 and 1 with
    /// that match, and 2 and 3 with a literal after the first or second way to
    /// the position before. The first way is the cheapest, and the second the
    /// cheapest that leaves another offset in front: what comes next may make
    /// up for its cost.
    ends: Vec<u8>,
    /// The recent offsets of both ways to the last positions.
    reps: Vec<[[u32; 3]; 2]>,
}

/// No match in `Path::last` starts further back.
const RING: usize = 64;
const _: () = assert!(MAX_LEN as usize <= RING);

/// A long match: where it starts, its offset and the recent ones after it.
#[derive(Clone, Copy)]
struct Long {
    start: u32,
    off: u32,
    reps: [u32; 3],
}

/// The end of one way to a position.
#[derive(Clone, Copy, Default)]
struct Tip {
    cost: u32,
    /// Literals since the last match.
    run: u32,
    /// The length of the match it ends with, or 1.
    len: u32,
    /// See `Path::ends`.
    end: u8,
    reps: [u32; 3],
}

/// No way at all.
const NONE: u32 = u32::MAX;
/// Most matches in `Path::longs`. Others are cut to [`MAX_LEN`].
const MOST_LONGS: usize = 1 << 16;

struct Counts {
    lits: [u32; 256],
    deltas: [u32; 256],
    cmds: [u32; 256],
    lens: [u32; 256],
    /// Length bytes of matches; `lens` has those of literals.
    match_lens: [u32; 256],
    offs: [u32; 256],
    high_offs: [u32; 256],
}

/// What things cost, in 1/256 of a bit. All are even.
#[derive(Clone)]
struct Prices {
    lits: [u32; 256],
    /// For blocks that follow each other: by the class of the literal before.
    by_class: [[u32; 256]; CLASSES],
    /// By literal count up to 3, offset kind and match length: the command
    /// and any length byte for the match.
    seqs: [[[u32; LENS + STEP]; 4]; 4],
    cmds: [u32; 256],
    lens: [u32; 256],
    match_lens: [u32; 256],
    /// By offset symbol, with its extra bits.
    offs: [u32; 256],
    /// Whether offset symbols hold the high bits.
    high: bool,
    delta: bool,
    steps: [i32; 512],
}

impl Default for Counts {
    fn default() -> Self {
        Counts {
            lits: [0; 256],
            deltas: [0; 256],
            cmds: [0; 256],
            lens: [0; 256],
            match_lens: [0; 256],
            offs: [0; 256],
            high_offs: [0; 256],
        }
    }
}
impl Default for Prices {
    fn default() -> Self {
        Prices {
            lits: [0; 256],
            by_class: [[0; 256]; CLASSES],
            seqs: [[[0; LENS + STEP]; 4]; 4],
            cmds: [0; 256],
            lens: [0; 256],
            match_lens: [0; 256],
            offs: [0; 256],
            high: false,
            delta: false,
            steps: [0; 512],
        }
    }
}

/// 256 * log2(x), rounded down, for x > 0.
pub(crate) fn log2(x: u32) -> u32 {
    const BITS: u32 = 11;
    static TABLE: [u8; 1 << BITS] = {
        let mut t = [0; 1 << BITS];
        let mut i = 0;
        while i < 1 << BITS {
            // Squaring doubles the logarithm: each carry is a bit of it.
            let mut m = (1u64 << 31) + ((i as u64) << (31 - BITS));
            let mut k = 0;
            while k < 8 {
                m = (m * m) >> 31;
                t[i] <<= 1;
                if m >> 32 != 0 {
                    m >>= 1;
                    t[i] |= 1;
                }
                k += 1;
            }
            i += 1;
        }
        t
    };
    let k = x.ilog2();
    let m = ((x as u64) << (32 - k)) as u32 >> (32 - BITS);
    k << 8 | TABLE[m as usize] as u32
}

/// The cost of each symbol by how often it occurs.
fn price(counts: &[u32; 256], out: &mut [u32; 256]) {
    let total = counts.iter().sum::<u32>();
    let all = log2(2 * total + 1);
    for (p, &c) in out.iter_mut().zip(counts) {
        // One bit is the least a symbol takes.
        // The lowest bit is free for the parser.
        *p = (all - log2(2 * c + (c == 0) as u32)).clamp(256, 12 << 8) & !1;
    }
}

/// The offsets after one is used, and which kind that was.
#[inline(always)]
fn use_offset(reps: [u32; 3], off: u32) -> ([u32; 3], u32) {
    let [a, b, c] = reps;
    if off == a {
        (reps, 0)
    } else if off == b {
        ([b, a, c], 1)
    } else if off == c {
        ([c, a, b], 2)
    } else {
        ([off, a, b], 3)
    }
}

fn length_byte(v: u32) -> (u8, u32) {
    if v < LONG {
        (v as u8, 0)
    } else {
        let (b, _, n) = split_long(v);
        (b, 8 * 256 * n as u32)
    }
}

impl Prices {
    fn offset(&self, off: u32) -> u32 {
        let sym = match self.high {
            true => split_offset_high(off).0,
            false => split_offset(off).0,
        };
        self.offs[sym as usize]
    }

    /// The match part of a sequence, for any length.
    fn seq(&self, run: usize, kind: usize, len: usize) -> u32 {
        let ml = len as u32;
        let more = MIN_MATCH as u32 + ML_MORE;
        self.cmds[command(run as u32, ml, kind as u32) as usize]
            + if ml >= more {
                let (b, extra) = length_byte(ml - more);
                self.match_lens[b as usize] + extra
            } else {
                0
            }
    }

    fn run(&self, n: u32) -> u32 {
        if n < LL_MORE {
            0
        } else {
            let (b, extra) = length_byte(n - LL_MORE);
            self.lens[b as usize] + extra
        }
    }

    /// What a literal adds after `run` others besides its own cost.
    #[inline(always)]
    fn step(&self, run: u32) -> u32 {
        self.steps[run.min(511) as usize] as u32
    }

    fn raise_offsets(&mut self, by: u32) {
        for p in &mut self.offs {
            *p += by;
        }
    }

    /// Sets the prices to what `c` implies.
    fn update(&mut self, c: &Counts) {
        let bits = |c: &[u32; 256], p: &[u32; 256]| -> u64 {
            c.iter().zip(p).map(|(&c, &p)| c as u64 * p as u64).sum()
        };
        let mut deltas = [0; 256];
        price(&c.deltas, &mut deltas);
        price(&c.lits, &mut self.lits);
        self.delta = bits(&c.deltas, &deltas) < bits(&c.lits, &self.lits);
        if self.delta {
            self.lits = deltas;
        }
        price(&c.cmds, &mut self.cmds);
        price(&c.lens, &mut self.lens);
        price(&c.match_lens, &mut self.match_lens);
        price(&c.offs, &mut self.offs);
        price(&c.high_offs, &mut deltas);
        self.high = bits(&c.high_offs, &deltas) < bits(&c.offs, &self.offs);
        if self.high {
            self.offs = deltas;
        }
        self.join();
    }

    /// Sets the prices to what the codes cost that earlier blocks have taught.
    fn learn(&mut self, l: &learnt::Encoder) {
        let of = |codes: &[u64; 256]| codes.map(|c| (c as u32 & 63) << 8);
        self.by_class = l.literals().each_ref().map(of);
        self.cmds = of(l.code(learnt::COMMANDS));
        self.lens = of(l.code(learnt::RUNS));
        self.match_lens = of(l.code(learnt::LENGTHS));
        self.offs = of(l.code(learnt::OFFSETS));
        (self.high, self.delta) = (false, false);
        self.join();
    }

    /// Works out the prices that follow from others.
    fn join(&mut self) {
        for (s, p) in self.offs.iter_mut().enumerate() {
            *p += (OFFSETS[s] >> 32) as u32 * 256;
        }
        for n in 0..511 {
            self.steps[n as usize] = self.run(n + 1) as i32 - self.run(n) as i32;
        }
        for run in 0..4 {
            for kind in 0..4 {
                for len in MIN_MATCH..LENS {
                    self.seqs[run][kind][len] = self.seq(run, kind, len);
                }
            }
        }
    }
}

/// Keeps the cheapest two of a new match and the ones there so far, unless
/// those have the same offset.
#[inline(always)]
fn keep(c: [&mut u32; 2], m: [&mut u32; 2], new: u32, this: u32) {
    let first = new < *c[0];
    let (low, low_m) = if first { (new, this) } else { (*c[0], *m[0]) };
    let (high, high_m) = if first { (*c[0], *m[0]) } else { (new, this) };
    let second = (high < *c[1]) & ((high_m ^ low_m) & OFF != 0);
    (*c[0], *m[0]) = (low, low_m);
    *c[1] = if second { high } else { *c[1] };
    *m[1] = if second { high_m } else { *m[1] };
}

/// The bits of a match that hold its offset.
const OFF: u32 = Match::new(1, 0).0 - 1;

impl Path {
    /// Offers a match at `i` that is longer than [`MAX_LEN`] cut to each of
    /// its last `tail` lengths, and returns how far the parser may skip: all
    /// that ends before those.
    #[inline(always)]
    fn offer_long(
        &mut self,
        i: usize,
        len: usize,
        off: u32,
        reps: [u32; 3],
        cost: impl Fn(usize) -> u32,
    ) -> usize {
        if self.longs.len() == MOST_LONGS {
            return 0;
        }
        let m = Match::new(0, self.longs.len() as u32);
        self.longs.push(Long {
            start: i as u32,
            off,
            reps: use_offset(reps, off).0,
        });
        let long = len >= NICE;
        let tail = if long { LAST } else { FEW };
        let ([c0, c1], [m0, m1]) = (&mut self.cost, &mut self.last);
        for l in (len - tail + 1).max(LENS)..=len {
            let at = i + l;
            let (c, old) = ([&mut c0[at], &mut c1[at]], [&mut m0[at].0, &mut m1[at].0]);
            keep(c, old, cost(l), m.0);
        }
        if long { len - tail + 1 } else { 0 }
    }

    /// Offers what `at` gives for each length from `a` to `b`: the cost of a
    /// match of that length at `i`, and the match.
    ///
    /// # Safety
    /// The path must go on for `b + STEP` positions after `i`.
    #[inline(always)]
    unsafe fn offer_all(&mut self, i: usize, a: usize, b: usize, at: impl Lengths) {
        let mut l = a;
        while l <= b {
            debug_assert!(i + l + STEP <= self.cost[0].len());
            let (c, m) = at.eight(l);
            let [c0, c1] = &mut self.cost;
            let [m0, m1] = &mut self.last;
            let of = |v: *mut u32| v.wrapping_add(i + l).cast::<[u32; STEP]>();
            // SAFETY: as the caller promises. All four are equally long, and
            // a `Match` is a u32.
            let (c0, c1, m0, m1) = unsafe {
                (
                    &mut *of(c0.as_mut_ptr()),
                    &mut *of(c1.as_mut_ptr()),
                    &mut *of(m0.as_mut_ptr().cast()),
                    &mut *of(m1.as_mut_ptr().cast()),
                )
            };
            let left = (b - l) as u32;
            for k in 0..STEP {
                let new = if k as u32 <= left { c[k] } else { NONE };
                keep(
                    [&mut c0[k], &mut c1[k]],
                    [&mut m0[k], &mut m1[k]],
                    new,
                    m[k],
                );
            }
            l += STEP;
        }
    }

    /// Match `k` of those that end at `i`, as its length and offset.
    #[inline(always)]
    fn ending(&self, i: usize, k: usize) -> [u32; 2] {
        let m = self.last[k][i];
        match m.len() {
            0 => {
                let long = &self.longs[m.off() as usize];
                [i as u32 - long.start, long.off]
            }
            len => [len, m.off()],
        }
    }

    /// The way that ends with that match.
    #[inline(always)]
    fn arrive(&self, i: usize, k: usize) -> Tip {
        let cost = self.cost[k][i];
        let mut tip = Tip {
            cost,
            ..Tip::default()
        };
        if cost == NONE {
            return tip;
        }
        tip.cost &= !1;
        tip.end = k as u8;
        let m = self.last[k][i];
        (tip.len, tip.reps) = match m.len() {
            0 => (MAX_LEN + 1, self.longs[m.off() as usize].reps),
            len => {
                let before = self.reps[(i - len as usize) % RING][cost as usize & 1];
                (len, use_offset(before, m.off()).0)
            }
        };
        tip
    }
}

/// Matches at one position by length.
trait Lengths {
    /// The costs and matches for the eight lengths from `l`. Those past the
    /// longest match may be anything, so sums must be free to wrap.
    fn eight(&self, l: usize) -> ([u32; STEP], [u32; STEP]);
}

/// One value for each length, and for a few more.
type ByLen = [u32; LENS + 2 * STEP];

#[inline(always)]
fn from<const N: usize>(v: &[u32; N], l: usize) -> [u32; STEP] {
    v[l..l + STEP].try_into().unwrap()
}

/// The length parts of eight matches, from length 0.
const RAMP: [u32; STEP] = {
    let mut r = [0; STEP];
    let mut k = 0;
    while k < STEP {
        r[k] = Match::new(k as u32, 0).0;
        k += 1;
    }
    r
};

/// All with one offset.
struct Same<'a> {
    cost: u32,
    off: u32,
    row: &'a [u32; LENS + STEP],
}

impl Lengths for Same<'_> {
    #[inline(always)]
    fn eight(&self, l: usize) -> ([u32; STEP], [u32; STEP]) {
        let (mut c, mut m) = (from(self.row, l), RAMP);
        let first = Match::new(l as u32, self.off).0;
        for k in 0..STEP {
            c[k] = c[k].wrapping_add(self.cost);
            m[k] = m[k].wrapping_add(first);
        }
        (c, m)
    }
}

/// Each with its own offset, and the cost up to and with that.
struct Nearest<'a> {
    cost: &'a ByLen,
    off: &'a ByLen,
    row: &'a [u32; LENS + STEP],
}

impl Lengths for Nearest<'_> {
    #[inline(always)]
    fn eight(&self, l: usize) -> ([u32; STEP], [u32; STEP]) {
        let (row, cost) = (from(self.row, l), from(self.cost, l));
        let (mut c, mut m) = (from(self.off, l), RAMP);
        let first = Match::new(l as u32, 0).0;
        for k in 0..STEP {
            m[k] = m[k].wrapping_add(first + c[k]);
            c[k] = row[k].wrapping_add(cost[k]);
        }
        (c, m)
    }
}

impl Optimal {
    /// See `Parser::link`.
    pub(crate) fn link(&mut self, log: u32, depth: usize) {
        let tree = self.tree.get_or_insert_default();
        tree.start((1 << log) + dict::MOST, depth);
        tree.catch_up(dict::text(), dict::LEN);
    }

    /// See `Parser::slide`.
    pub(crate) fn slide(&mut self, by: usize) {
        if let Some(t) = &mut self.tree {
            t.slide(by);
        }
    }

    /// Makes room for chunks of up to `longest` bytes. Returns how many matches
    /// there is room for.
    fn room(&mut self, longest: usize) -> usize {
        let most = longest * 5 + MOST;
        if self.ends.len() < longest {
            self.matches.resize(most, Match::default());
            self.ends.resize(longest, 0);
            let nodes = longest + LENS + 2 * STEP;
            for k in 0..2 {
                self.path.cost[k].resize(nodes, 0);
                self.path.last[k].resize(nodes, Match::default());
            }
            self.path.longs.reserve(MOST_LONGS);
            self.path.ends.resize(longest + 1, 0);
            self.path.reps.resize(RING, [[0; 3]; 2]);
        }
        most
    }

    /// The same as [`run`](Self::run) for a block that follows others. Their codes
    /// say what things cost, and one pass will do.
    #[inline(always)]
    fn run_linked(&mut self, out: &mut Sink) {
        let s = out.src;
        let mut from = out.at();
        let most = self.room((s.len() - from).min(CHUNK));
        self.tree.as_mut().unwrap().catch_up(s, from);
        self.prices.learn(out.learnt().expect("they have codes"));
        self.prices.raise_offsets(SHY);
        while from < s.len() {
            let mut to = (from + CHUNK).min(s.len());
            let mut n = 0;
            let tree = self.tree.as_mut().unwrap();
            for p in from..to {
                if n + MOST > most {
                    to = p;
                    break;
                }
                n += tree.visit::<true>(s, p, &mut self.matches[n..]);
                self.ends[p - from] = n as u32;
            }
            let part = Part {
                s,
                from,
                to,
                reps: out.reps(),
            };
            self.parse::<true>(&part);
            for q in &self.seqs {
                out.seq(q.pos as usize, q.len as usize, q.off);
            }
            out.end_chunk(to);
            from = to;
        }
    }

    #[inline(always)]
    pub(crate) fn run(&mut self, out: &mut Sink) {
        if self.tree.is_some() {
            return self.run_linked(out);
        }
        let s = out.src;
        let first = out.at();
        self.finder.start(s, first, MIN_MATCH as u32, WINDOW);
        let most = self.room((s.len() - first).min(CHUNK));
        let mut from = first;
        while from < s.len() {
            let mut to = (from + CHUNK).min(s.len());
            let mut n = 0;
            for p in from..to {
                if n + MOST > most {
                    to = p;
                    break;
                }
                // SAFETY: `p` is in the block; there is room for the most
                // matches one position can have.
                let more = unsafe {
                    self.finder
                        .matches(s, &mut self.matches[n..], MIN_MATCH as u32)
                };
                self.finder.note(&self.matches[n..n + more]);
                n += more;
                self.ends[p - from] = n as u32;
            }
            // The first chunk starts from a guess at the prices, the others
            // from those of the chunk before.
            if from == first {
                self.guess(&s[from..to]);
            }
            let part = Part {
                s,
                from,
                to,
                reps: out.reps(),
            };
            self.passes(&part);
            for q in &self.seqs {
                out.seq(q.pos as usize, q.len as usize, q.off);
            }
            out.end_chunk(to);
            from = to;
        }
    }

    /// Parses and prices a chunk a few times over.
    #[inline(always)]
    fn passes(&mut self, part: &Part) {
        for k in 0..PASSES {
            self.prices.raise_offsets(if k == 0 { WARY } else { SHY });
            self.parse::<false>(part);
            count(&self.seqs, part, &mut self.counts);
            self.prices.update(&self.counts);
        }
    }

    /// Prices for the first pass.
    fn guess(&mut self, s: &[u8]) {
        let c = &mut self.counts;
        *c = Counts::default();
        for &b in s {
            c.lits[b as usize] += 1;
        }
        c.deltas[0] = 1;
        for ll in 0..4u32 {
            for ml in 0..16u32 {
                for kind in 0..4u32 {
                    c.cmds[(ll | ml << 2 | kind << 6) as usize] =
                        4096 / ((ll + 1) * (ml + 2) * (4 - kind));
                }
            }
        }
        for v in 0..256u32 {
            c.lens[v as usize] = 4096 / (v + 4);
            c.match_lens[v as usize] = 4096 / (v + 4);
            c.offs[v as usize] = if v < 184 { 16 } else { 0 };
        }
        self.prices.update(c);
        self.prices.delta = false;
        price(&c.lits, &mut self.prices.lits);
    }

    /// Finds the cheapest parse of `from..to` at the current prices.
    #[inline(always)]
    fn parse<const LINKED: bool>(&mut self, part: &Part) {
        let &Part { s, from, to, reps } = part;
        let n = to - from;
        let text = Bytes(s);
        // Matches are cut at the end of the chunk. Looking past it would take
        // time in proportion to the block for each.
        let in_chunk = Bytes(&s[..to]);
        let (path, p) = (&mut self.path, &self.prices);
        let nodes = n + LENS + 2 * STEP;
        assert!(path.cost.iter().all(|c| c.len() >= nodes));
        assert!(path.last.iter().all(|c| c.len() >= nodes));
        assert!(path.ends.len() > n && self.ends.len() >= n);
        for c in &mut path.cost {
            c[..n + LENS + STEP].fill(NONE);
        }
        path.longs.clear();
        // The cheapest way to here, and the cheapest that leaves another
        // offset in front.
        let none = Tip {
            cost: NONE,
            ..Tip::default()
        };
        let mut tips = [none; 2];
        tips[0] = Tip {
            cost: 0,
            reps,
            ..Tip::default()
        };
        // The nearest offset for each length, and the cost up to and with it.
        let (mut near, mut near_cost): (ByLen, ByLen) =
            ([0; LENS + 2 * STEP], [0; LENS + 2 * STEP]);
        // Where the long match that `i` is in ends, and the most that is worth
        // paying before that.
        let (mut quiet, mut landing) = (0, 0);
        let mut i = 0;
        loop {
            if i > 0 {
                // Ways that end with a match, and those that go on with a
                // literal.
                let b = s[from + i - 1];
                let more = |k: usize| {
                    let t = tips[k];
                    if t.cost == NONE {
                        return t;
                    }
                    let last = t.reps[0] as usize;
                    let mut b = b;
                    if p.delta && from + i > last {
                        b = b.wrapping_sub(s[from + i - 1 - last]);
                    }
                    let literal = if LINKED {
                        // The one before the last match, if that had any. This
                        // is a guess where there was another match in front.
                        let back = 2 + if t.run > 0 { 0 } else { t.len as usize };
                        let last = (from + i).checked_sub(back).map_or(0, |p| s[p]);
                        p.by_class[CLASS[last as usize] as usize][b as usize]
                    } else {
                        p.lits[b as usize]
                    };
                    Tip {
                        cost: (t.cost + literal).wrapping_add(p.step(t.run)),
                        run: t.run + 1,
                        len: 1,
                        end: 2 | k as u8,
                        reps: t.reps,
                    }
                };
                let found = [path.arrive(i, 0), path.arrive(i, 1), more(0), more(1)];
                let mut first = found[0];
                for t in &found[1..] {
                    if t.cost < first.cost {
                        first = *t;
                    }
                }
                let mut second = none;
                for t in &found {
                    if t.cost < second.cost && t.reps[0] != first.reps[0] {
                        second = *t;
                    }
                }
                if second.cost != NONE && second.cost - first.cost > APART {
                    second = none;
                }
                tips = [first, second];
            }
            path.ends[i] = tips[0].end | tips[1].end << 2;
            path.reps[i % RING] = [tips[0].reps, tips[1].reps];
            if i == n {
                break;
            }
            let at = from + i;
            let Tip {
                cost, run, reps, ..
            } = tips[0];
            // Inside a long match only offsets used before are looked at, as
            // one may go on after a difference, and where that came too late
            // to pay nothing is.
            let inside = i < quiet;
            if inside && cost > landing {
                tips = [none; 2];
                i = quiet;
                continue;
            }
            // Where a match already passes for no more, nothing good starts.
            if n - i < 4 || path.cost[0][i + 1] <= cost {
                i += 1;
                continue;
            }
            let ll = run.min(LL_MORE) as usize;
            let rows = &p.seqs[ll];
            // Longer matches than `known` are still to be offered.
            let mut known = MIN_MATCH - 1;
            let mut jump = 0;
            let mut end_cost = cost;
            for (kind, &off) in reps.iter().enumerate() {
                let o = off as usize;
                if at < o {
                    continue;
                }
                // SAFETY: four bytes are left, and `o <= at`.
                let differs = unsafe { text.u32(at) ^ text.u32(at - o) } << 8 != 0;
                if differs
                    || (inside || (kind == 0 && run == 0 && tips[0].len < MAX_LEN))
                        && o < at
                        && s[at - 1] == s[at - 1 - o]
                {
                    continue;
                }
                let len = in_chunk.common(at - o, at);
                let row = &rows[kind];
                let short = len.min(MAX_LEN as usize);
                // SAFETY: the path has room for all lengths past the chunk.
                unsafe { path.offer_all(i, MIN_MATCH, short, Same { cost, off, row }) };
                if len > MAX_LEN as usize {
                    let skip = path.offer_long(i, len, off, reps, |l| cost + p.seq(ll, kind, l));
                    if skip > jump {
                        (jump, end_cost) = (skip, path.cost[0][i + len]);
                    }
                }
                known = known.max(len);
            }
            // The other way can only be of use for its offsets.
            let other = tips[1];
            if other.cost != NONE {
                let ll = other.run.min(LL_MORE) as usize;
                let cost = other.cost | 1;
                for (kind, &off) in other.reps.iter().enumerate() {
                    let o = off as usize;
                    if at < o || reps.contains(&off) {
                        continue;
                    }
                    // SAFETY: as above.
                    let differs = unsafe { text.u32(at) ^ text.u32(at - o) } << 8 != 0;
                    if differs
                        || (inside || (kind == 0 && other.run == 0 && other.len < MAX_LEN))
                            && o < at
                            && s[at - 1] == s[at - 1 - o]
                    {
                        continue;
                    }
                    let len = in_chunk.common(at - o, at);
                    let row = &p.seqs[ll][kind];
                    let short = len.min(MAX_LEN as usize);
                    // SAFETY: as above.
                    unsafe { path.offer_all(i, MIN_MATCH, short, Same { cost, off, row }) };
                    if len > MAX_LEN as usize {
                        path.offer_long(i, len, off, other.reps, |l| cost + p.seq(ll, kind, l));
                    }
                }
            }
            let first = if i == 0 { 0 } else { self.ends[i - 1] } as usize;
            let list = &self.matches[first..self.ends[i] as usize];
            if !inside
                && let Some(&longest) = list.first()
                && longest.len() as usize > known
            {
                let start = known + 1;
                for m in list.iter().rev() {
                    let len = m.len() as usize;
                    let mut l = known + 1;
                    let c = cost + p.offset(m.off());
                    // Whole vectors: the next match writes over the excess.
                    while l <= len {
                        near[l..l + STEP].fill(m.off());
                        near_cost[l..l + STEP].fill(c);
                        l += STEP;
                    }
                    known = known.max(len);
                }
                let end = known.min(n - i);
                let all = Nearest {
                    cost: &near_cost,
                    off: &near,
                    row: &rows[3],
                };
                // SAFETY: as above.
                unsafe { path.offer_all(i, start, end, all) };
                if known == MAX_LEN as usize {
                    // It may be longer still, and an older one longer than it.
                    let mut off = longest.off() as usize;
                    let mut best = end;
                    for _ in 0..OLDER {
                        let far = at + best;
                        // SAFETY: `best` is at least 8 unless the chunk ends.
                        let better = best < n - i
                            && (best < 8
                                || unsafe { text.u64(far - 7) == text.u64(far - 7 - off) });
                        if better {
                            let len = in_chunk.common(at - off, at);
                            if len > best {
                                best = len;
                                let cost = cost + p.offset(off as u32);
                                let skip = path.offer_long(i, len, off as u32, reps, |l| {
                                    cost + p.seq(ll, 3, l)
                                });
                                if skip > jump {
                                    (jump, end_cost) = (skip, path.cost[0][i + len]);
                                }
                            }
                        }
                        let next = if LINKED {
                            0
                        } else {
                            self.finder.older(at - off)
                        };
                        if next == 0 {
                            break;
                        }
                        off += next;
                    }
                }
            }
            if i + jump > quiet {
                quiet = i + jump;
                landing = end_cost + NEW_START;
            }
            i += 1;
        }
        // Walk back along the cheapest path.
        self.seqs.clear();
        self.seqs.reserve(CHUNK / MIN_MATCH + 1);
        let (mut i, mut k) = (n, 0);
        while i > 0 {
            let end = path.ends[i] as usize >> (2 * k) & 3;
            k = end & 1;
            if end & 2 != 0 {
                i -= 1;
                continue;
            }
            let [len, off] = path.ending(i, k);
            k = path.cost[k][i] as usize & 1;
            i -= len as usize;
            let pos = (from + i) as u32;
            self.seqs.push(Seq { pos, len, off });
        }
        self.seqs.reverse();
    }
}

/// Counts the symbols of a parse.
fn count(seqs: &[Seq], part: &Part, c: &mut Counts) {
    let &Part { s, from, to, .. } = part;
    let mut reps = part.reps;
    let mut at = from;
    let lits = |c: &mut Counts, at: usize, end: usize, off: usize| {
        for p in at..end {
            let b = s[p];
            c.lits[b as usize] += 1;
            let d = if p >= off {
                b.wrapping_sub(s[p - off])
            } else {
                b
            };
            c.deltas[d as usize] += 1;
        }
    };
    *c = Counts::default();
    for q in seqs {
        let pos = q.pos as usize;
        lits(c, at, pos, reps[0] as usize);
        let run = (pos - at) as u32;
        let (next, kind) = use_offset(reps, q.off);
        reps = next;
        c.cmds[command(run, q.len, kind) as usize] += 1;
        if run >= LL_MORE {
            c.lens[length_byte(run - LL_MORE).0 as usize] += 1;
        }
        let more = MIN_MATCH as u32 + ML_MORE;
        if q.len >= more {
            c.match_lens[length_byte(q.len - more).0 as usize] += 1;
        }
        if kind == 3 {
            c.offs[split_offset(q.off).0 as usize] += 1;
            c.high_offs[split_offset_high(q.off).0 as usize] += 1;
        }
        at = pos + q.len as usize;
    }
    lits(c, at, to, reps[0] as usize);
}
