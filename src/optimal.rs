//! Optimal parsing, for level 8.
//!
//! The block is parsed a chunk at a time. Knowing all matches at every
//! position and what each symbol costs, the cheapest way to write the text up
//! to each position follows from the cheapest ways to earlier ones. Costs
//! come from the parse before, so each pass over a chunk improves on the last.

use crate::lz::*;
use crate::lzenc::Sink;
use crate::parse::Bytes;
use crate::suffix::{Finder, MAX_LEN, Match};

/// Matches from this length on are taken without weighing alternatives.
const NICE: usize = 256;
/// How many positions with the same [`MAX_LEN`] bytes are compared to find
/// the longest match.
const OLDER: usize = 4;
/// Most matches a position can have: one of each length.
const MOST: usize = MAX_LEN as usize + 1;
/// Lengths with a price of their own, rounded up to whole vectors.
const LENS: usize = MAX_LEN as usize + 1;
const STEP: usize = 8;

/// Prices that come from a parse with many short matches make those cheap and
/// the literals they stand for dear, so the next parse has many too. In text
/// with random parts, such as hashes in JSON, that costs 5%. So every few
/// chunks a parse that starts from much dearer offsets is tried as well, and
/// the winner's start is used until the next trial.
const TRIAL: usize = 8;
/// How much dearer, in 1/256 of a bit.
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
    /// The matches in the chunk, and where those of each position end.
    matches: Vec<Match>,
    ends: Vec<u32>,
    path: Path,
    seqs: Vec<Seq>,
    counts: Counts,
    prices: Prices,
    /// The other prices and parse while two are compared.
    start: Prices,
    other: Vec<Seq>,
}

/// What to parse: `from..to` of `s`, after `reps`.
struct Part<'a> {
    s: &'a [u8],
    from: usize,
    to: usize,
    reps: [u32; 3],
}

/// The cheapest way found to each position of the chunk.
#[derive(Default)]
struct Path {
    cost: Vec<u32>,
    /// The match that ends there. A literal has length 1; length 0 means
    /// that the length is in `long`.
    last: Vec<Match>,
    long: Vec<u32>,
    state: Vec<State>,
}

/// What the text before a position means for what comes next.
#[derive(Clone, Copy, Default)]
#[repr(align(16))]
struct State {
    /// The recent offsets.
    reps: [u32; 3],
    /// Literals since the last match.
    run: u32,
}

struct Counts {
    lits: [u32; 256],
    deltas: [u32; 256],
    cmds: [u32; 256],
    lens: [u32; 256],
    offs: [u32; 256],
}

/// What things cost, in 1/256 of a bit.
#[derive(Clone)]
struct Prices {
    lits: [u32; 256],
    /// By literal count up to 3, offset kind and match length: the command
    /// and any length byte for the match.
    seqs: [[[u32; LENS + STEP]; 4]; 4],
    cmds: [u32; 256],
    lens: [u32; 256],
    /// By offset symbol, with its extra bits.
    offs: [u32; 256],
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
            offs: [0; 256],
        }
    }
}
impl Default for Prices {
    fn default() -> Self {
        Prices {
            lits: [0; 256],
            seqs: [[[0; LENS + STEP]; 4]; 4],
            cmds: [0; 256],
            lens: [0; 256],
            offs: [0; 256],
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
        *p = (all - log2(2 * c + (c == 0) as u32)).clamp(256, 12 << 8);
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
    fn length(&self, v: u32) -> u32 {
        let (b, extra) = length_byte(v);
        self.lens[b as usize] + extra
    }

    /// The match part of a sequence, for any length.
    fn seq(&self, run: usize, kind: usize, len: usize) -> u32 {
        let ml = len as u32;
        let more = MIN_MATCH as u32 + ML_MORE;
        self.cmds[command(run as u32, ml, kind as u32) as usize]
            + if ml >= more {
                self.length(ml - more)
            } else {
                0
            }
    }

    fn run(&self, n: u32) -> u32 {
        if n < LL_MORE {
            0
        } else {
            self.length(n - LL_MORE)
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

    /// Sets the prices to what `c` implies, and returns what all of `c` costs
    /// at those.
    fn update(&mut self, c: &Counts) -> u64 {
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
        price(&c.offs, &mut self.offs);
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
        let lits = if self.delta { &c.deltas } else { &c.lits };
        bits(lits, &self.lits)
            + bits(&c.cmds, &self.cmds)
            + bits(&c.lens, &self.lens)
            + bits(&c.offs, &self.offs)
    }
}

impl Path {
    /// Offers a match of `len` bytes that ends at `to`.
    #[inline(always)]
    fn offer(&mut self, to: usize, cost: u32, len: usize, off: u32) {
        if cost < self.cost[to] {
            self.cost[to] = cost;
            self.long[to] = len as u32;
            let len = if len <= MAX_LEN as usize {
                len as u32
            } else {
                0
            };
            self.last[to] = Match::new(len, off);
        }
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
            debug_assert!(i + l + STEP <= self.cost.len());
            let (c, m) = at.eight(l);
            // SAFETY: as the caller promises. `last` is as long as `cost`,
            // and a `Match` is a u32.
            let (cost, last) = unsafe {
                (
                    &mut *self.cost.as_mut_ptr().add(i + l).cast::<[u32; STEP]>(),
                    &mut *self.last.as_mut_ptr().add(i + l).cast::<[u32; STEP]>(),
                )
            };
            let left = (b - l) as u32;
            for k in 0..STEP {
                let better = (c[k] < cost[k]) & (k as u32 <= left);
                cost[k] = if better { c[k] } else { cost[k] };
                last[k] = if better { m[k] } else { last[k] };
            }
            l += STEP;
        }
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
    #[inline(always)]
    pub(crate) fn run(&mut self, out: &mut Sink) {
        let s = out.src;
        self.finder.start(s, MIN_MATCH as u32);
        let longest = s.len().min(CHUNK);
        let most = longest * 8 + MOST;
        if self.ends.len() < longest {
            self.matches.resize(most, Match::default());
            self.ends.resize(longest, 0);
            let nodes = longest + LENS + 2 * STEP;
            self.path.cost.resize(nodes, 0);
            self.path.last.resize(nodes, Match::default());
            self.path.long.resize(nodes, 0);
            self.path.state.resize(nodes, State::default());
        }
        let mut from = 0;
        let mut chunk = 0;
        let mut wary = false;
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
                let more = unsafe { self.finder.visit(&mut self.matches[n..]) };
                let longest = self.matches[n];
                let alike = more > 0 && longest.len() == MAX_LEN;
                self.finder.alike[p] = if alike { longest.off() } else { 0 };
                n += more;
                self.ends[p - from] = n as u32;
            }
            // The first chunk starts from a guess at the prices, the others
            // from those of the chunk before.
            if from == 0 {
                self.guess(&s[..to]);
            }
            let part = Part {
                s,
                from,
                to,
                reps: out.reps(),
            };
            let passes = 1 + (from == 0) as u32;
            if chunk % TRIAL == 0 {
                self.start.clone_from(&self.prices);
                let bold = self.passes(&part, SHY, passes);
                std::mem::swap(&mut self.start, &mut self.prices);
                std::mem::swap(&mut self.other, &mut self.seqs);
                wary = self.passes(&part, WARY, 2) < bold;
                if !wary {
                    std::mem::swap(&mut self.start, &mut self.prices);
                    std::mem::swap(&mut self.other, &mut self.seqs);
                }
            } else if wary {
                self.passes(&part, WARY, 2);
            } else {
                self.passes(&part, SHY, passes);
            }
            chunk += 1;
            for q in &self.seqs {
                out.seq(q.pos as usize, q.len as usize, q.off);
            }
            out.end_chunk(to);
            from = to;
        }
    }

    /// Parses and prices a chunk a few times over. New offsets cost `first`
    /// more than they should in the first pass and [`SHY`] more in the
    /// others. Returns what the last parse costs.
    #[inline(always)]
    fn passes(&mut self, part: &Part, first: u32, n: u32) -> u64 {
        let mut total = 0;
        for k in 0..n {
            self.prices.raise_offsets(if k == 0 { first } else { SHY });
            self.parse(part);
            self.count(part);
            total = self.prices.update(&self.counts);
        }
        total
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
            c.offs[v as usize] = if v < 184 { 16 } else { 0 };
        }
        self.prices.update(c);
        self.prices.delta = false;
        price(&c.lits, &mut self.prices.lits);
    }

    /// Finds the cheapest parse of `from..to` at the current prices.
    #[inline(always)]
    fn parse(&mut self, part: &Part) {
        let &Part { s, from, to, reps } = part;
        let n = to - from;
        let text = Bytes(s);
        // Matches are cut at the end of the chunk. Looking past it would take
        // time in proportion to the block for each.
        let in_chunk = Bytes(&s[..to]);
        let (path, p) = (&mut self.path, &self.prices);
        assert!(path.cost.len() >= n + LENS + 2 * STEP && self.ends.len() >= n);
        assert!(path.last.len() == path.cost.len() && path.state.len() == path.cost.len());
        path.cost[..n + LENS + STEP].fill(u32::MAX);
        path.cost[0] = 0;
        path.state[0] = State { reps, run: 0 };
        // The nearest offset for each length, and the cost up to and with it.
        let (mut near, mut near_cost): (ByLen, ByLen) =
            ([0; LENS + 2 * STEP], [0; LENS + 2 * STEP]);
        let mut i = 0;
        while i < n {
            let at = from + i;
            if i > 0 {
                let m = path.last[i];
                path.state[i] = if m.len() == 1 {
                    let mut state = path.state[i - 1];
                    state.run += 1;
                    state
                } else {
                    let len = if m.len() == 0 { path.long[i] } else { m.len() };
                    let before = path.state[i - len as usize].reps;
                    State {
                        reps: use_offset(before, m.off()).0,
                        run: 0,
                    }
                };
            }
            let cost = path.cost[i];
            let State { reps, run } = path.state[i];
            // A literal.
            let mut b = s[at];
            if p.delta && at >= reps[0] as usize {
                b = b.wrapping_sub(s[at - reps[0] as usize]);
            }
            let c = (cost + p.lits[b as usize]).wrapping_add(p.step(run));
            if c < path.cost[i + 1] {
                path.cost[i + 1] = c;
                path.last[i + 1] = Match::new(1, 0);
            }
            // Where a match already passes for no more, nothing good starts.
            if n - i < 4 || path.cost[i + 1] <= cost {
                i += 1;
                continue;
            }
            let ll = run.min(LL_MORE) as usize;
            let rows = &p.seqs[ll];
            // Longer matches than `known` are still to be offered.
            let mut known = MIN_MATCH - 1;
            let mut jump = 1;
            for (kind, &off) in reps.iter().enumerate() {
                let o = off as usize;
                // SAFETY: four bytes are left, and `o <= at`.
                if at < o || unsafe { text.u32(at) ^ text.u32(at - o) } << 8 != 0 {
                    continue;
                }
                let len = in_chunk.common(at - o, at);
                let row = &rows[kind];
                let short = len.min(MAX_LEN as usize);
                // SAFETY: the path has room for all lengths past the chunk.
                unsafe { path.offer_all(i, MIN_MATCH, short, Same { cost, off, row }) };
                if len > MAX_LEN as usize {
                    path.offer(i + len, cost + p.seq(ll, kind, len), len, off);
                    if len >= NICE {
                        jump = jump.max(len);
                    }
                }
                known = known.max(len);
            }
            let first = if i == 0 { 0 } else { self.ends[i - 1] } as usize;
            let list = &self.matches[first..self.ends[i] as usize];
            if let Some(&longest) = list.first()
                && longest.len() as usize > known
            {
                let start = known + 1;
                for m in list.iter().rev() {
                    let len = m.len() as usize;
                    let mut l = known + 1;
                    let c = cost + p.offs[split_offset(m.off()).0 as usize];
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
                                let c = cost
                                    + p.offs[split_offset(off as u32).0 as usize]
                                    + p.seq(ll, 3, len);
                                path.offer(i + len, c, len, off as u32);
                            }
                        }
                        let next = self.finder.alike[at - off] as usize;
                        if next == 0 {
                            break;
                        }
                        off += next;
                    }
                    if best >= NICE {
                        jump = jump.max(best);
                    }
                }
            }
            i += jump;
        }
        // Walk back along the cheapest path.
        self.seqs.clear();
        self.seqs.reserve(CHUNK / MIN_MATCH + 1);
        let mut i = n;
        while i > 0 {
            let m = path.last[i];
            let len = if m.len() == 0 { path.long[i] } else { m.len() };
            if len > 1 {
                self.seqs.push(Seq {
                    pos: (from + i) as u32 - len,
                    len,
                    off: m.off(),
                });
            }
            i -= len as usize;
        }
        self.seqs.reverse();
    }

    /// Counts the symbols of the parse.
    fn count(&mut self, part: &Part) {
        let &Part { s, from, to, .. } = part;
        let mut reps = part.reps;
        let c = &mut self.counts;
        *c = Counts::default();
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
        for q in &self.seqs {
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
                c.lens[length_byte(q.len - more).0 as usize] += 1;
            }
            if kind == 3 {
                c.offs[split_offset(q.off).0 as usize] += 1;
            }
            at = pos + q.len as usize;
        }
        lits(c, at, to, reps[0] as usize);
    }
}
