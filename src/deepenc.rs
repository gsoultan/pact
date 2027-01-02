//! Encoder for level 9: writes what `deepparse` finds; see `deep` for the
//! format.

use crate::deep::*;
use crate::deepparse::{self, PART, Parser, Seq};
use crate::huff;
use crate::lz;
use crate::lzenc::split_offsets;
use crate::optimal::log2;
use crate::varint;

/// Compresses blocks. Keep one per thread to reuse its tables.
pub(crate) struct Encoder {
    parser: Parser,
    writer: Writer,
    fast_x86: bool,
}

/// Up to this length a block is sure to be a single chunk.
pub(crate) const SHORT: usize = PART;

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            parser: Parser::new(),
            writer: Writer::new(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same for the smallest blocks, whatever time they take the decoder.
    pub(crate) fn smallest(mut self) -> Self {
        self.writer = self.writer.smallest();
        self
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Puts the coded block for `src` in `dst`, from `at` on. Returns false,
    /// leaving `dst` as it was, if the block would take `max` bytes or more.
    /// For blocks no longer than [`SHORT`], something else may be there, which
    /// is then kept.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, at: usize, src: &[u8], max: usize) -> bool {
        debug_assert!(at == dst.len() || src.len() <= SHORT);
        if src.is_empty() {
            return false;
        }
        self.writer.begin(at, max);
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.encode_x86(dst, src) },
            // SAFETY: this asks nothing of the CPU.
            _ => unsafe { self.encode_any::<deepparse::Plain>(dst, src) },
        }
    }

    /// [`encode_any`](Self::encode_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2, LZCNT and POPCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    unsafe fn encode_x86(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        // SAFETY: as the caller promises.
        unsafe { self.encode_any::<deepparse::x86::V3>(dst, src) }
    }

    /// # Safety
    /// The CPU must have the features of `K`.
    #[inline(always)]
    unsafe fn encode_any<K: deepparse::Kernel>(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        let mut fits = true;
        // SAFETY: as the caller promises.
        unsafe {
            self.parser.run::<K>(src, |seqs, to| {
                fits = self.writer.part(dst, src, seqs, to);
                fits
            })
        };
        fits
    }
}

/// The counts a half owns: where they start and how many there are.
#[derive(Clone, Copy, Default)]
struct Span {
    start: u16,
    width: u16,
}

impl Span {
    #[inline(always)]
    fn of(f: &Counts, s: usize) -> Span {
        Span {
            start: f[s],
            width: f[s + 1] - f[s],
        }
    }
}

/// A byte on its way to the coder: its high half, then its low one.
type Halves = [Span; 2];

/// Collects bytes in the order the decoder will meet them.
struct Recorder<'a> {
    bytes: &'a mut Vec<Halves>,
    /// What came through each state since its last byte ended.
    open: [Halves; LANES],
    low: [bool; LANES],
}

impl Ans for Recorder<'_> {
    #[inline(always)]
    fn half(&mut self, state: usize, f: &Counts, want: usize) -> usize {
        self.open[state][self.low[state] as usize] = Span::of(f, want);
        self.low[state] ^= true;
        want
    }
    #[inline(always)]
    fn end(&mut self, state: usize) {
        self.bytes.push(self.open[state]);
    }
}

/// What the choice of weights needs to know about a literal: which one is for
/// it, its low half, and the counts that half has in both of its rows.
#[derive(Clone, Copy)]
struct Low {
    spans: [Span; 2],
    weight: u8,
    half: u8,
}

impl Low {
    /// How many counts the half gets from weight `k`, about.
    #[inline(always)]
    fn width(&self, k: u8) -> usize {
        let [v, w] = WEIGHTS[k as usize & 31].map(|w| w as u32);
        let [a, b] = self.spans.map(|s| s.width as u32);
        ((a * v + b * w) >> 16) as usize + 1
    }

    /// Those it gets.
    #[inline(always)]
    fn span(&self, k: u8) -> Span {
        let [v, w] = WEIGHTS[k as usize & 31];
        let [a, b] = self.spans;
        let start = share(a.start, v) + share(b.start, w) + self.half as u16;
        let next = match self.half {
            15 => TOTAL as u16,
            half => share(a.start + a.width, v) + share(b.start + b.width, w) + half as u16 + 1,
        };
        Span {
            start,
            width: next - start,
        }
    }
}

/// Runs of literals may be plain from one of these lengths on.
const LIMITS: [usize; 5] = [1, 8, 16, 32, 64];
/// What a literal that is not plain counts extra for the time it takes the
/// decoder, in 1/256 of a bit.
const DEAR: u64 = 144;
/// What one of the other bytes counts extra if it is predicted. They take the
/// decoder less time.
const DEAR_OTHER: u64 = 64;
/// For literals, chunks do without that until the model has seen this many literals. What it
/// has not seen it predicts badly, so otherwise it might never get to learn what
/// it could use in the rest of the block. More than this makes files a little
/// smaller still, but decoding clearly slower.
const LEARN: u64 = 1 << (15 - lz::SMALLER);
/// But only if at least this much of the block comes after the chunk.
const LATER: usize = 1 << (20 - lz::SMALLER);

/// The last of the [`LIMITS`] that a run of `n` literals reaches.
#[inline(always)]
fn class(n: usize) -> usize {
    LIMITS[1..].iter().filter(|&&l| l <= n).count()
}

/// One chunk: the matches in it and where it starts and ends.
#[derive(Clone, Copy)]
struct Chunk<'a> {
    src: &'a [u8],
    seqs: &'a [Seq],
    from: usize,
    end: usize,
    /// The most recent offset at its start.
    last: u32,
}

impl Chunk<'_> {
    /// Calls `f` with the start and length of each run of literals and the
    /// most recent offset there.
    #[inline(always)]
    fn runs(&self, mut f: impl FnMut(usize, usize, usize)) {
        let (mut at, mut last) = (self.from, self.last);
        for s in self.seqs {
            f(at, s.pos as usize - at, last as usize);
            at = (s.pos + s.len) as usize;
            last = s.off;
        }
        f(at, self.end - at, last as usize);
    }

    /// The byte `off` before `i`, or 0 where the block has none.
    #[inline(always)]
    fn back(&self, i: usize, off: usize) -> u8 {
        if i >= off { self.src[i - off] } else { 0 }
    }
}

/// Writes chunks. Its buffers never grow.
pub(crate) struct Writer {
    /// The matches of the chunk that is being gathered, and where it starts
    /// and ends so far.
    seqs: Vec<Seq>,
    from: usize,
    to: usize,
    reps: [u32; 3],
    /// [`DEAR`] and [`DEAR_OTHER`], or 0.
    dear: u64,
    dear_other: u64,
    rows: Rows,
    /// The literals' rows before the chunk, and the others.
    saved: Vec<Row>,
    others: Vec<Row>,
    /// Codes for commands, lengths of runs, those of matches, and offset
    /// symbols, and the sections with those.
    fixed: [huff::Encoder; 4],
    sections: Vec<u8>,
    /// The lengths of runs and those of matches.
    apart: [Vec<u8>; 2],
    /// Whether those are as they were at the start of the block.
    fresh: bool,
    /// How many literals the model has seen in this block.
    learnt: u64,
    /// What the literals start from in this chunk, coded.
    start_list: Vec<u8>,
    weights: Weights,
    cmds: Vec<u8>,
    lens: Vec<u8>,
    len_contexts: Vec<u8>,
    new: Vec<u32>,
    offs: Vec<u8>,
    off_contexts: Vec<u8>,
    extra: Vec<u8>,
    longs: Vec<u8>,
    bytes: Vec<Halves>,
    lows: Vec<Low>,
    words: Vec<u32>,
    plain: Vec<u8>,
    code: huff::Encoder,
    /// The coded chunk.
    out: Vec<u8>,
    /// Where the block starts in the output, where its next chunk goes, and
    /// what it must end before.
    start: usize,
    next: usize,
    limit: usize,
    /// What something with so many of the counts takes, in 1/256 of a bit.
    bits: Vec<u16>,
}

impl Writer {
    /// See [`Encoder::smallest`].
    fn smallest(mut self) -> Self {
        (self.dear, self.dear_other) = (0, 0);
        self
    }

    pub(crate) fn new() -> Self {
        let mut rows = Rows::new();
        let saved = rows.literals().to_vec();
        let others = rows.others().to_vec();
        let bits = (0..=TOTAL).map(|n| {
            let bits = F_BITS as f64 - (n.max(1) as f64).log2();
            (bits * 256.0).round() as u16
        });
        // At most one byte for each command, two length bytes, and a symbol
        // for its offset.
        let bytes = 4 * lz::MAX_SEQS + lz::CHUNK;
        Writer {
            seqs: Vec::with_capacity(lz::MAX_SEQS),
            from: 0,
            to: 0,
            reps: lz::FIRST_REPS,
            dear: DEAR,
            dear_other: DEAR_OTHER,
            rows,
            saved,
            others,
            fixed: Default::default(),
            sections: Vec::with_capacity(4 * huff::section_room(lz::MAX_SEQS)),
            apart: [0; 2].map(|_| Vec::with_capacity(lz::MAX_SEQS)),
            fresh: true,
            learnt: 0,
            start_list: Vec::with_capacity(huff::section_room(START_LEN)),
            weights: EVEN,
            cmds: Vec::with_capacity(lz::MAX_SEQS),
            lens: Vec::with_capacity(2 * lz::MAX_SEQS),
            len_contexts: vec![0; 2 * lz::MAX_SEQS + 1],
            new: Vec::with_capacity(lz::MAX_SEQS),
            offs: Vec::with_capacity(lz::MAX_SEQS),
            off_contexts: vec![0; lz::MAX_SEQS + 1],
            extra: Vec::with_capacity(3 * lz::MAX_SEQS + 16),
            longs: Vec::with_capacity(8 * (lz::CHUNK / lz::LONG as usize + 2)),
            bytes: Vec::with_capacity(bytes),
            lows: Vec::with_capacity(lz::CHUNK),
            words: Vec::with_capacity(bytes),
            plain: Vec::with_capacity(lz::CHUNK),
            code: huff::Encoder::default(),
            out: Vec::with_capacity(4 * bytes),
            start: 0,
            next: 0,
            limit: 0,
            bits: bits.collect(),
        }
    }

    /// Starts a block at `at` in the output that has to take less than `max`
    /// bytes.
    pub(crate) fn begin(&mut self, at: usize, max: usize) {
        (self.start, self.next, self.limit) = (at, at, at + max);
        self.seqs.clear();
        (self.from, self.to) = (0, 0);
        self.reps = lz::FIRST_REPS;
        self.rows.reset();
        self.rows.reset_literals(&NO_START);
        self.fresh = true;
        self.learnt = 0;
        self.weights = EVEN;
        self.code.reset();
        for c in &mut self.fixed {
            c.reset();
        }
    }

    /// Takes the matches of the next part of the block `src`, up to `to`.
    /// Returns false once it is clear that the block takes too much. Then none
    /// of it is left in `dst`.
    pub(crate) fn part(&mut self, dst: &mut Vec<u8>, src: &[u8], seqs: &[Seq], to: usize) -> bool {
        // Two parts make a chunk, if they fit in one.
        let fits = self.seqs.len() + seqs.len() <= lz::MAX_SEQS && to - self.from <= lz::CHUNK;
        if !fits && !self.chunk(dst, src) {
            return false;
        }
        self.seqs.extend_from_slice(seqs);
        self.to = to;
        let full = to - self.from > lz::CHUNK - PART / 2;
        !(full || to == src.len()) || self.chunk(dst, src)
    }

    /// Writes the chunk that was gathered and starts another. Returns false
    /// if the block takes too much with it.
    #[inline(never)]
    fn chunk(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        let seqs = std::mem::take(&mut self.seqs);
        self.code(&Chunk {
            src,
            seqs: &seqs,
            from: self.from,
            end: self.to,
            last: self.reps[0],
        });
        self.seqs = seqs;
        self.seqs.clear();
        self.from = self.to;
        let fits = self.next + self.out.len() < self.limit;
        if fits {
            dst.truncate(self.next);
            dst.extend_from_slice(&self.out);
            self.next = dst.len();
        } else if self.next > self.start {
            dst.truncate(self.start);
        }
        fits
    }

    /// Codes a chunk into `out`.
    fn code(&mut self, c: &Chunk) {
        self.split(c);
        self.bytes.clear();
        let [n_lens, n_offs] =
            list_contexts(&self.cmds, &mut self.len_contexts, &mut self.off_contexts);
        debug_assert!(n_lens == self.lens.len() && n_offs == self.offs.len());
        let mut ends = [0; 4];
        self.others.copy_from_slice(self.rows.others());
        self.sections.clear();
        let mut flags = 0;
        let (rows, bytes) = (&mut self.rows, &mut self.bytes);
        ends[0] = stream(rows, &Commands, &mut self.cmds, bytes);
        if self.fixed(0, 0) {
            flags |= FLAG_FIXED[0];
            ends[0] = 0;
        }
        let (rows, bytes) = (&mut self.rows, &mut self.bytes);
        let of = Lengths(&self.len_contexts[..n_lens]);
        ends[1] = stream(rows, &of, &mut self.lens, bytes);
        if self.fixed(1, ends[0]) {
            flags |= FLAG_FIXED[1];
            ends[1] = ends[0];
        }
        let (rows, bytes) = (&mut self.rows, &mut self.bytes);
        let of = Offsets(&self.off_contexts[..n_offs]);
        ends[2] = stream(rows, &of, &mut self.offs, bytes);
        if self.fixed(2, ends[1]) {
            flags |= FLAG_FIXED[2];
            ends[2] = ends[1];
        }
        let shortest = self.literals(c, &mut flags);
        ends[3] = self.bytes.len();
        let states = self.pour(ends);

        let out = &mut self.out;
        out.clear();
        out.extend_from_slice(&[flags, shortest]);
        let last = c.seqs.last().map_or(c.from, |s| (s.pos + s.len) as usize);
        for n in [
            c.seqs.len(),
            c.end - last,
            self.plain.len(),
            self.extra.len(),
            self.longs.len(),
            self.words.len(),
        ] {
            varint::put(out, n as u64);
        }
        if flags & FLAG_WEIGHTS != 0 {
            for eight in self.weights.chunks(8) {
                let bits = eight.iter().rev().fold(0u64, |v, &k| v << 5 | k as u64);
                out.extend_from_slice(&bits.to_le_bytes()[..5]);
            }
        }
        if flags & FLAG_START != 0 {
            out.extend_from_slice(&self.start_list);
        }
        for x in states {
            out.extend_from_slice(&x.to_le_bytes());
        }
        // The words were made back to front.
        out.extend(self.words.iter().rev().flat_map(|w| w.to_le_bytes()));
        out.extend_from_slice(&self.sections);
        if !self.plain.is_empty() {
            // SAFETY: this asks nothing of the CPU.
            unsafe { self.code.encode::<false>(out, &self.plain, 8, false) };
        }
        out.extend_from_slice(&self.extra);
        out.extend_from_slice(&self.longs);
    }

    /// Decides whether stream `k`, which was modelled and starts at `start` in
    /// the list of bytes, gets a code of its own instead. That takes the
    /// decoder less time. If so, writes its sections and undoes the modelling.
    fn fixed(&mut self, k: usize, start: usize) -> bool {
        let bits = |s: &Span| self.bits[s.width as usize] as u64;
        let all = self.bytes[start..].as_flattened();
        let cost = all.iter().map(bits).sum::<u64>() / 256;
        let n = (self.bytes.len() - start) as u64;
        let at = self.sections.len();
        for list in &mut self.apart {
            list.clear();
        }
        let (codes, lists) = match k {
            0 => (0..1, [&self.cmds[..], &[]]),
            1 => {
                for (&l, &c) in self.lens.iter().zip(&self.len_contexts) {
                    self.apart[(c >= OF_MATCH) as usize].push(l);
                }
                (1..3, self.apart.each_ref().map(|l| &l[..]))
            }
            _ => (3..4, [&self.offs[..], &[]]),
        };
        let before = self.fixed.clone();
        for (c, list) in self.fixed[codes].iter_mut().zip(lists) {
            // SAFETY: this asks nothing of the CPU.
            unsafe { c.encode::<false>(&mut self.sections, list, 8, false) };
        }
        let size = 8 * (self.sections.len() - at) as u64;
        if n == 0 || size > cost + n * self.dear_other / 256 {
            self.sections.truncate(at);
            self.fixed = before;
            return false;
        }
        let rows = PARTS[k].clone();
        self.rows.others()[rows.clone()].copy_from_slice(&self.others[rows]);
        self.bytes.truncate(start);
        true
    }

    /// Splits the matches of a chunk into the streams they are sent in.
    fn split(&mut self, c: &Chunk) {
        self.cmds.clear();
        self.lens.clear();
        self.new.clear();
        self.longs.clear();
        let mut at = c.from as u32;
        for s in c.seqs {
            let ll = s.pos - at;
            let [a, b, d] = self.reps;
            let (kind, reps) = if s.off == a {
                (0, [a, b, d])
            } else if s.off == b {
                (1, [b, a, d])
            } else if s.off == d {
                (2, [d, a, b])
            } else {
                self.new.push(s.off);
                (3, [s.off, a, b])
            };
            self.reps = reps;
            let ml = s.len - MIN_MATCH as u32;
            let cmd = kind << 6 | ll.min(lz::LL_MORE) << 4 | ml.min(lz::ML_MORE);
            self.cmds.push(cmd as u8);
            for (v, min) in [(ll, lz::LL_MORE), (ml, lz::ML_MORE)] {
                if v >= min + lz::LONG {
                    let (b, more, n) = lz::split_long(v - min);
                    self.lens.push(b);
                    self.longs.extend_from_slice(&more[..n]);
                } else if v >= min {
                    self.lens.push((v - min) as u8);
                }
            }
            at = s.pos + s.len;
        }
        // SAFETY: this asks nothing of the CPU.
        unsafe { split_offsets::<false>(&self.new, &mut self.offs, &mut self.extra) };
    }

    /// Decides which literals are plain, lists those and models the others.
    /// Returns how long a run must be to be plain, or 0 if none are. The first
    /// chunk that returns anything but 1 is the one that may bring a start.
    fn literals(&mut self, c: &Chunk, flags: &mut u8) -> u8 {
        self.plain.clear();
        // How often each byte comes, as it is and as a delta.
        let mut counts = [[[0u32; 256]; 2]; LIMITS.len()];
        let mut sizes = [0u64; LIMITS.len()];
        c.runs(|at, n, last| {
            let [raw, delta] = &mut counts[class(n)];
            sizes[class(n)] += n as u64;
            for i in at..at + n {
                raw[c.src[i] as usize] += 1;
                delta[c.src[i].wrapping_sub(c.back(i, last)) as usize] += 1;
            }
        });
        let all = sizes.iter().sum::<u64>();
        if all == 0 {
            // Not 0: that would use up the start, see `fresh`.
            return 1;
        }
        // The cost of plain literals from each limit on, and whether deltas
        // are cheaper. Those have to earn the time they take.
        let mut plain = [(0, false); LIMITS.len()];
        let (mut sum, mut n) = ([[0u32; 256]; 2], 0);
        for k in (0..LIMITS.len()).rev() {
            n += sizes[k];
            for (s, c) in sum.iter_mut().flatten().zip(counts[k].iter().flatten()) {
                *s += c;
            }
            let [raw, delta] = sum.each_ref().map(huff::cost);
            plain[k] = (raw.min(delta + n / 8), delta + n / 8 < raw);
        }
        // What literals in runs of the first `k` classes would like to start from.
        let start_for = |k: usize| {
            let mut c = [0u32; 256];
            for class in &counts[..k] {
                for (c, n) in c.iter_mut().zip(&class[0]) {
                    *c += n;
                }
            }
            shares(&c)
        };
        let start = self.bytes.len();
        let mut best = (plain[0].0, 0);
        let hopeless = all >= 1 << 14 && sum.iter().all(looks_random);
        if !hopeless {
            self.saved.copy_from_slice(self.rows.literals());
            if self.fresh {
                self.rows.reset_literals(&start_for(LIMITS.len()));
            }
            let costs = self.model(c, usize::MAX);
            let learns = self.learnt < LEARN && c.src.len() - c.end >= LATER;
            let dear = if learns { 0 } else { self.dear };
            let mut others = 0;
            for k in 1..=LIMITS.len() {
                others += costs[k - 1] + sizes[k - 1] * dear / 256;
                let more = plain.get(k).map_or(0, |p| p.0);
                if others + more < best.0 {
                    best = (others + more, k);
                }
            }
        }
        let k = best.1;
        let limit = LIMITS.get(k).map_or(usize::MAX, |&l| l);
        if !hopeless && (self.fresh || k < LIMITS.len()) {
            self.rows.literals().copy_from_slice(&self.saved);
            self.bytes.truncate(start);
            if k > 0 {
                let cost = self.model(c, limit).iter().sum();
                if self.fresh && self.start(c, limit, start, &start_for(k), cost) {
                    *flags |= FLAG_START;
                }
            }
        }
        self.fresh &= k == 0;
        self.learnt += sizes[..k].iter().sum::<u64>();
        if k < LIMITS.len() {
            let list = &mut self.plain;
            let delta = plain[k].1;
            c.runs(|at, n, last| {
                if n < limit {
                } else if delta {
                    list.extend((at..at + n).map(|i| c.src[i].wrapping_sub(c.back(i, last))));
                } else {
                    list.extend_from_slice(&c.src[at..at + n]);
                }
            });
            *flags |= if delta { FLAG_DELTA } else { 0 };
        }
        if k > 0 {
            self.settle(start, flags);
        }
        if self.plain.is_empty() {
            0
        } else {
            limit as u8
        }
    }

    /// Models the literals in runs shorter than `limit` once more, now with
    /// `shares` for what they start from. That is undone unless it saves more
    /// than the list of shares takes. Before, they took `cost` bits, and come
    /// from `start` on in the list.
    fn start(&mut self, c: &Chunk, limit: usize, start: usize, shares: &Start, cost: u64) -> bool {
        self.start_list.clear();
        // SAFETY: this asks nothing of the CPU.
        unsafe {
            (self.code).encode::<false>(&mut self.start_list, shares.as_flattened(), 8, false)
        };
        self.bytes.truncate(start);
        self.rows.reset_literals(shares);
        let less = self.model(c, limit).iter().sum::<u64>() + 8 * self.start_list.len() as u64;
        if less < cost {
            return true;
        }
        self.code.reset();
        self.bytes.truncate(start);
        self.rows.literals().copy_from_slice(&self.saved);
        self.model(c, limit);
        false
    }

    /// Models the literals in runs shorter than `limit`: high halves are
    /// done, low ones wait for their weights. Returns about how many bits
    /// those in runs of each class take.
    fn model(&mut self, c: &Chunk, limit: usize) -> [u64; LIMITS.len()] {
        self.lows.clear();
        let mut sum = [0u64; LIMITS.len()];
        let (rows, lows, bytes) = (&mut self.rows, &mut self.lows, &mut self.bytes);
        let (weights, bits) = (&self.weights, &self.bits[..]);
        c.runs(|at, n, last| {
            if n >= limit {
                return;
            }
            let mut cost = 0u64;
            for i in at..at + n {
                let first = i == at;
                let like = c.back(i, last);
                let near = c.back(i, if first { 1 } else { 2 });
                let (high, half) = (c.src[i] as usize >> 4, c.src[i] as usize & 15);
                let r = literal_high(near, like, first);
                let was = rows.get(r);
                let span = Span::of(&average(&was), high);
                rows.learn(r, was, &COUNTED[high]);
                let r = literal_low(like, first, high);
                let was = rows.get(r);
                let weight = weight(first, high) as u8;
                let low = Low {
                    spans: was.map(|q| {
                        let start = q.0[half] as u16;
                        let next = q.0.get(half + 1).map_or(ROW_SUM as u16, |&n| n as u16);
                        Span {
                            start,
                            width: next - start,
                        }
                    }),
                    weight,
                    half: half as u8,
                };
                rows.learn(r, was, &BARE[half]);
                let width = low.width(weights[weight as usize]);
                cost += bits[span.width as usize] as u64 + bits[width] as u64;
                bytes.push([span, Span::default()]);
                lows.push(low);
            }
            sum[class(n)] += cost;
        });
        sum.map(|s| s / 256)
    }

    /// Picks the weights for the low halves of the literals that start at
    /// `start` in the list, and fills those in.
    fn settle(&mut self, start: usize, flags: &mut u8) {
        let best = best_weights(&self.lows, &self.weights);
        let cost = |w: &Weights| -> u64 {
            let bits = |l: &Low| self.bits[l.width(w[l.weight as usize])] as u64;
            self.lows.iter().map(bits).sum()
        };
        // They take 160 bits.
        if best != self.weights && cost(&best) + 160 * 256 < cost(&self.weights) {
            self.weights = best;
            *flags |= FLAG_WEIGHTS;
        }
        for (b, l) in self.bytes[start..].iter_mut().zip(&self.lows) {
            b[1] = l.span(self.weights[l.weight as usize]);
        }
    }

    /// Runs the coder over the bytes, last to first, into `words`. `ends` is
    /// where each stream ends. Returns the states the decoder starts from.
    fn pour(&mut self, ends: [usize; 4]) -> [u64; LANES] {
        self.words.clear();
        let mut states = [LOW; LANES];
        let mut to = ends[3];
        for from in [ends[2], ends[1], ends[0], 0] {
            for (i, &[high, low]) in self.bytes[from..to].iter().enumerate().rev() {
                let x = &mut states[i % LANES];
                if *x >= (high.width as u64 * low.width as u64) << 33 {
                    self.words.push(*x as u32);
                    *x >>= 32;
                }
                for s in [low, high] {
                    let w = s.width as u64;
                    *x = ((*x / w) << F_BITS) + *x % w + s.start as u64;
                }
            }
            to = from;
        }
        states
    }
}

/// Models the stream `s`, whose bytes are `buf`. Returns where it ends in the
/// list `bytes`.
fn stream(rows: &mut Rows, s: &impl Stream, buf: &mut [u8], bytes: &mut Vec<Halves>) -> usize {
    let mut all = Recorder {
        bytes,
        open: Default::default(),
        low: [false; LANES],
    };
    code(rows, s, &mut all, buf, 0, usize::MAX);
    bytes.len()
}

/// What bytes that come this often should start from.
fn shares(counts: &[u32; 256]) -> Start {
    let of = |counts: [u32; 16]| -> Shares {
        let most = log2(counts.into_iter().max().unwrap_or(0).max(1));
        // Half a bit less likely is one step down.
        counts.map(|c| match c {
            0 => 0,
            c => 15u32.saturating_sub((most - log2(c) + 64) / 128).max(1) as u8,
        })
    };
    let (sixteens, _) = counts.as_chunks::<16>();
    std::array::from_fn(|i| match i {
        0 => of(std::array::from_fn(|h| sixteens[h].iter().sum())),
        _ => of(sixteens[i - 1]),
    })
}

/// Whether bytes with these counts are so close to uniform that no context is
/// likely to help.
fn looks_random(counts: &[u32; 256]) -> bool {
    let n = counts.iter().map(|&c| c as u64).sum::<u64>();
    // The chi-squared statistic: about 255 for uniform bytes, and more by
    // 1.4 for every bit that coding them saves.
    let squares = counts.iter().map(|&c| c as u64 * c as u64).sum::<u64>();
    squares / n.div_ceil(256) < n + 300 + n / 32
}

/// The weights that suit the literals `lows` best. Those that are for none of
/// them stay as in `now`.
fn best_weights(lows: &[Low], now: &Weights) -> Weights {
    const ROUNDS: usize = 8;
    let mut n = [0u32; 32];
    for l in lows {
        n[l.weight as usize & 31] += 1;
    }
    // Expectation maximization: a row's weight becomes its share of the
    // counts that came true.
    let mut v = [0.5f32; 32];
    for _ in 0..ROUNDS {
        // Two imaginary literals that prefer neither.
        let mut share = [1f32; 32];
        for l in lows {
            let k = l.weight as usize & 31;
            let [a, b] = l.spans.map(|x| x.width as f32 + 0.5);
            share[k] += v[k] * a / (v[k] * a + (1.0 - v[k]) * b);
        }
        for k in 0..32 {
            v[k] = share[k] / (n[k] as f32 + 2.0);
        }
    }
    std::array::from_fn(|k| {
        if n[k] > 0 {
            (v[k] * 31.0).round() as u8
        } else {
            now[k]
        }
    })
}
