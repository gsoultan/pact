//! Decoder for level 9; see `deep` for the format.

use crate::Error;
use crate::deep::*;
use crate::huff;
use crate::lz;
use crate::lzdec::{self, BATCH, BIG, Batch, Chunk, Cursor, SLACK};
use crate::varint;

/// Expands blocks. Keep one per thread to reuse its tables.
pub(crate) struct Decoder {
    rows: Rows,
    /// Whether the block has yet to come to a chunk that predicts literals.
    fresh: bool,
    weights: Weights,
    /// For the plain literals.
    code: huff::Decoder,
    wide: huff::Wide,
    with: Buffers,
    len_contexts: Box<[u8]>,
    off_contexts: Box<[u8]>,
    fast_x86: bool,
}

/// What a chunk is unpacked into.
struct Buffers {
    /// For the lengths of runs and of matches, offset symbols and commands.
    codes: [huff::Decoder; 4],
    lits: Box<[u8]>,
    cmds: Box<[u8]>,
    lens: Box<[u8]>,
    off_syms: Box<[u8]>,
    offs: Box<[u32]>,
}

/// Where the coder's states and words come from.
struct Source<'a> {
    states: &'a mut [u64; LANES],
    words: &'a [[u8; 4]],
    /// The next word. It may run past the end: the words after it are 0.
    at: usize,
    /// The state for the next literal.
    turn: usize,
}

impl Ans for Source<'_> {
    #[inline(always)]
    fn half(&mut self, state: usize, f: &Counts, _: usize) -> usize {
        let x = &mut self.states[state];
        let v = (*x as u32 & (TOTAL - 1)) as u16;
        // The symbol whose counts hold `v`: the last entry not above it.
        let s = f[1..16].iter().map(|&c| (c <= v) as u16).sum::<u16>() as usize & 15;
        let width = (f[s + 1] - f[s]) as u64;
        *x = width * (*x >> F_BITS) + (v - f[s]) as u64;
        s
    }

    #[inline(always)]
    fn end(&mut self, state: usize) {
        let x = &mut self.states[state];
        if *x < LOW {
            let w = self
                .words
                .get(self.at)
                .map_or(0, |w| u32::from_le_bytes(*w));
            *x = *x << 32 | w as u64;
            self.at += 1;
        }
    }
}

/// Where decoding a block has got to.
struct State<'a> {
    out: &'a mut [u8],
    op: usize,
    reps: [u32; 3],
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Decoder {
            rows: Rows::new(),
            fresh: true,
            weights: EVEN,
            code: huff::Decoder::default(),
            wide: huff::Wide::default(),
            with: Buffers {
                codes: Default::default(),
                lits: vec![0; lz::MAX_LITS + SLACK].into(),
                cmds: vec![0; lz::MAX_SEQS].into(),
                lens: vec![0; 2 * lz::MAX_SEQS + SLACK].into(),
                off_syms: vec![0; lz::MAX_SEQS].into(),
                offs: vec![0; lz::MAX_SEQS + SLACK].into(),
            },
            len_contexts: vec![0; 2 * lz::MAX_SEQS + SLACK].into(),
            off_contexts: vec![0; lz::MAX_SEQS + SLACK].into(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self.code = self.code.plain();
        self.with.codes = self.with.codes.map(huff::Decoder::plain);
        self
    }

    /// Decodes the block `src` into `out`, which must be exactly the block's
    /// raw length.
    pub(crate) fn decode(&mut self, out: &mut [u8], src: &[u8]) -> Result<(), Error> {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { x86::reset(&mut self.rows) },
            _ => self.rows.reset(),
        }
        self.fresh = true;
        self.weights = EVEN;
        self.code.reset();
        for c in &mut self.with.codes {
            c.reset();
        }
        let mut st = State {
            out,
            op: 0,
            reps: lz::FIRST_REPS,
        };
        let mut p = 0;
        while p < src.len() {
            p = self.chunk(&mut st, src, p)?;
        }
        if st.op != st.out.len() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Decodes the chunk at `src[p..]` and returns where it ends.
    fn chunk(&mut self, st: &mut State, src: &[u8], mut p: usize) -> Result<usize, Error> {
        let take = |p: &mut usize, n: usize| -> Result<&[u8], Error> {
            let b = src
                .get(*p..)
                .and_then(|s| s.get(..n))
                .ok_or(Error::Corrupt)?;
            *p += n;
            Ok(b)
        };
        let number = |p: &mut usize, max: usize| -> Result<usize, Error> {
            let (v, k) = varint::get(src.get(*p..).ok_or(Error::Corrupt)?).ok_or(Error::Corrupt)?;
            *p += k;
            if v > max as u64 {
                return Err(Error::Corrupt);
            }
            Ok(v as usize)
        };
        let with = &mut self.with;
        let flags = take(&mut p, 1)?[0];
        let shortest = take(&mut p, 1)?[0];
        let known = FLAG_FIXED
            .iter()
            .fold(FLAG_DELTA | FLAG_WEIGHTS | FLAG_START, |a, b| a | b);
        if flags & !known != 0 {
            return Err(Error::Corrupt);
        }
        let n_seqs = number(&mut p, lz::MAX_SEQS)?;
        let tail = number(&mut p, lz::MAX_LITS)?;
        let n_plain = number(&mut p, lz::MAX_LITS)?;
        let n_extra = number(&mut p, 4 * n_seqs)?;
        let n_longs = number(&mut p, 8 * n_seqs)?;
        let n_words = number(&mut p, 4 * lz::MAX_SEQS + 2 * lz::MAX_LITS)?;
        if n_seqs + tail == 0 {
            return Err(Error::Corrupt);
        }
        if flags & FLAG_WEIGHTS != 0 {
            let packed = take(&mut p, 20)?.as_chunks::<5>().0;
            for (eight, b) in self.weights.as_chunks_mut::<8>().0.iter_mut().zip(packed) {
                let bits = b.iter().rev().fold(0u64, |v, &b| v << 8 | b as u64);
                for (i, w) in eight.iter_mut().enumerate() {
                    *w = (bits >> (5 * i)) as u8 & 31;
                }
            }
        }
        if shortest != 1 && std::mem::take(&mut self.fresh) {
            let mut start = NO_START;
            if flags & FLAG_START != 0 {
                let list = start.as_flattened_mut();
                self.code
                    .decode(list, START_LEN, src, &mut p, &mut self.wide)?;
                if list.iter().any(|&s| s > 15) {
                    return Err(Error::Corrupt);
                }
            }
            match self.fast_x86 {
                // SAFETY: `fast_x86` is set only on CPUs with these features.
                #[cfg(target_arch = "x86_64")]
                true => unsafe { x86::reset_literals(&mut self.rows, &start) },
                _ => self.rows.reset_literals(&start),
            }
        } else if flags & FLAG_START != 0 {
            return Err(Error::Corrupt);
        }
        #[cfg(target_arch = "x86_64")]
        x86::prepare(&mut self.rows, &self.weights);
        let mut states = [0; LANES];
        for (x, b) in states
            .iter_mut()
            .zip(take(&mut p, 8 * LANES)?.as_chunks().0)
        {
            *x = u64::from_le_bytes(*b);
            if !(LOW..LOW << 32).contains(x) {
                return Err(Error::Corrupt);
            }
        }
        let mut source = Source {
            states: &mut states,
            words: take(&mut p, 4 * n_words)?.as_chunks().0,
            at: 0,
            turn: 0,
        };

        let cmds = &mut with.cmds[..n_seqs];
        let fixed = FLAG_FIXED.map(|f| flags & f != 0);
        if fixed[0] {
            with.codes[3].decode(cmds, n_seqs, src, &mut p, &mut self.wide)?;
        } else {
            stream(&mut self.rows, &Commands, &mut source, cmds, self.fast_x86);
        }
        let (lens, offs) = (&mut *self.len_contexts, &mut *self.off_contexts);
        let [n_lens, n_offs] = match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { x86::list_contexts(cmds, lens, offs) },
            _ => list_contexts(cmds, lens, offs),
        };
        // From here on commands are laid out like those of `lz`.
        for c in cmds {
            *c = *c >> 4 & 3 | (*c & 15) << 2 | *c & 0xc0;
        }
        let of = Lengths(&self.len_contexts[..n_lens]);
        let lens = &mut with.lens[..n_lens];
        if fixed[1] {
            let n =
                of.0.iter()
                    .map(|&c| (c >= OF_MATCH) as usize)
                    .sum::<usize>();
            // There is room for these where the plain literals will go.
            let (a, b) = with.lits.split_at_mut(lz::MAX_LITS / 2);
            with.codes[0].decode(a, n_lens - n, src, &mut p, &mut self.wide)?;
            with.codes[1].decode(b, n, src, &mut p, &mut self.wide)?;
            match self.fast_x86 {
                // SAFETY: `fast_x86` is set only on CPUs with these features.
                #[cfg(target_arch = "x86_64")]
                true => unsafe { x86::merge(lens, of.0, a, b) },
                _ => merge(lens, of.0, a, b),
            }
        } else {
            stream(&mut self.rows, &of, &mut source, lens, self.fast_x86);
        }
        let of = Offsets(&self.off_contexts[..n_offs]);
        let syms = &mut with.off_syms[..n_offs];
        if fixed[2] {
            with.codes[2].decode(syms, n_offs, src, &mut p, &mut self.wide)?;
        } else {
            stream(&mut self.rows, &of, &mut source, syms, self.fast_x86);
        }

        let mut lits = &with.lits[..];
        if n_plain > 0 {
            let raw = (self.code).decode_or_borrow(
                &mut with.lits,
                n_plain,
                src,
                &mut p,
                &mut self.wide,
            )?;
            lits = lzdec::with_slack(raw, &mut with.lits, src, p);
        }
        let extra = src.get(p..).ok_or(Error::Corrupt)?;
        take(&mut p, n_extra)?;
        let offs = &mut with.offs[..n_offs];
        let mut at = 0;
        lzdec::offsets(self.fast_x86, false, offs, syms, extra, &mut at);
        if at.div_ceil(8) != n_extra {
            return Err(Error::Corrupt);
        }
        let longs = take(&mut p, n_longs)?;

        let c = Chunk {
            cmds: &with.cmds[..n_seqs],
            lens: &with.lens,
            n_lens,
            runs: &[],
            n_runs: 0,
            offs: &with.offs,
            n_offs,
            longs,
            lits,
            n_lits: n_plain,
        };
        let how = How {
            shortest: match shortest {
                0 => usize::MAX,
                n => n as usize,
            },
            delta: flags & FLAG_DELTA != 0,
            tail,
            weights: self.weights,
        };
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { run_x86(st, &c, &how, &mut self.rows, &mut source) },
            _ => run::<lzdec::Plain>(st, &c, &how, &mut self.rows, &mut source),
        }?;
        if source.at != source.words.len() || *source.states != [LOW; LANES] {
            return Err(Error::Corrupt);
        }
        Ok(p)
    }
}

/// Puts the lengths of runs `a` and those of matches `b` in one list, in the
/// order that `contexts` tells. Neither may be empty.
fn merge(to: &mut [u8], contexts: &[u8], a: &[u8], b: &[u8]) {
    let (mut i, mut k) = (0, 0);
    for (to, &c) in to.iter_mut().zip(contexts) {
        let of_match = c >= OF_MATCH;
        let (x, y) = (a[i.min(a.len() - 1)], b[k.min(b.len() - 1)]);
        *to = std::hint::select_unpredictable(of_match, y, x);
        k += of_match as usize;
        i += !of_match as usize;
    }
}

/// Decodes the stream `s` into `buf`.
fn stream(rows: &mut Rows, s: &impl Stream, source: &mut Source, buf: &mut [u8], fast_x86: bool) {
    let from = match fast_x86 && buf.len() / LANES > 2 {
        #[cfg(target_arch = "x86_64")]
        true => {
            // The fast code looks two bytes back.
            code(rows, s, source, buf, 0, 2);
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            unsafe { x86::lanes(rows, s, source, buf) }
        }
        _ => 0,
    };
    code(rows, s, source, buf, from, usize::MAX);
}

/// How a chunk's literals are coded.
struct How {
    /// Runs from this length on are plain.
    shortest: usize,
    delta: bool,
    /// Literals after the last sequence.
    tail: usize,
    weights: Weights,
}

/// The part of the decoder that has a version for newer CPUs.
trait Kernel: lzdec::Kernel {
    /// Asks the cache for the byte at `p`, which may be anywhere.
    fn fetch(p: *const u8);

    /// Decodes `n` literals to `to`, at least one. `last` is the most recent
    /// offset.
    ///
    /// # Safety
    /// `to` must be valid for `n` bytes, with the larger of `last` and 2 valid
    /// before it, `last` not 0, and there must be `n` words left.
    unsafe fn literals(
        rows: &mut Rows,
        weights: &Weights,
        source: &mut Source,
        to: *mut u8,
        n: usize,
        last: usize,
    );
}

impl Kernel for lzdec::Plain {
    fn fetch(_: *const u8) {}

    #[inline(always)]
    unsafe fn literals(
        rows: &mut Rows,
        weights: &Weights,
        source: &mut Source,
        to: *mut u8,
        n: usize,
        last: usize,
    ) {
        for i in 0..n {
            // SAFETY: the caller vouches for these.
            unsafe {
                let to = to.add(i);
                let near = *to.sub(1 + (i > 0) as usize);
                *to = literal(rows, weights, source, near, *to.sub(last), i == 0);
            }
        }
    }
}

/// Decodes one literal; see [`literal_high`] for what it is given.
#[inline(always)]
fn literal(
    rows: &mut Rows,
    weights: &Weights,
    source: &mut Source,
    near: u8,
    like: u8,
    first: bool,
) -> u8 {
    let state = source.turn;
    source.turn = (state + 1) % LANES;
    let r = literal_high(near, like, first);
    let was = rows.get(r);
    let high = source.half(state, &average(&was), 0);
    rows.learn(r, was, &COUNTED[high]);
    let r = literal_low(like, first, high);
    let was = rows.get(r);
    let low = source.half(state, &blend(&was, weights[weight(first, high)]), 0);
    rows.learn(r, was, &BARE[low]);
    source.end(state);
    (high << 4 | low) as u8
}

/// [`run`] compiled for x86-64-v3.
///
/// # Safety
/// The CPU must have AVX2, BMI1, BMI2, LZCNT and POPCNT.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
unsafe fn run_x86(
    st: &mut State,
    c: &Chunk,
    how: &How,
    rows: &mut Rows,
    source: &mut Source,
) -> Result<(), Error> {
    run::<lzdec::x86::V3>(st, c, how, rows, source)
}

impl State<'_> {
    /// One run of literals and one match with every byte checked, for the ends
    /// of the buffers.
    #[cold]
    #[inline(never)]
    fn careful(
        &mut self,
        c: &Chunk,
        how: &How,
        rows: &mut Rows,
        source: &mut Source,
        lp: &mut usize,
        [ll, ml, off, last]: [usize; 4],
    ) -> Result<(), Error> {
        let mid = self.op + ll;
        let end = mid + ml;
        if end > self.out.len() || (ml > 0 && off.wrapping_sub(1) >= mid) {
            return Err(Error::Corrupt);
        }
        let plain = ll >= how.shortest;
        let mut lits = &[][..];
        if plain {
            let rest = c.lits[..c.n_lits].get(*lp..).ok_or(Error::Corrupt)?;
            lits = rest.get(..ll).ok_or(Error::Corrupt)?;
            *lp += ll;
        }
        for i in self.op..mid {
            let back = |o: usize| if i >= o { self.out[i - o] } else { 0 };
            self.out[i] = if !plain {
                let first = i == self.op;
                let near = back(if first { 1 } else { 2 });
                literal(rows, &how.weights, source, near, back(last), first)
            } else if how.delta {
                lits[i - self.op].wrapping_add(back(last))
            } else {
                lits[i - self.op]
            };
        }
        lzdec::repeat(self.out, mid, end, off);
        self.op = end;
        Ok(())
    }
}

/// Runs a chunk's sequences.
#[inline(always)]
fn run<K: Kernel>(
    st: &mut State,
    c: &Chunk,
    how: &How,
    rows: &mut Rows,
    source: &mut Source,
) -> Result<(), Error> {
    let mut b = Batch::new();
    let mut at = Cursor {
        lens_at: 0,
        runs_at: 0,
        offs_at: 0,
        longs: c.longs,
        reps: st.reps,
    };
    let mut lp = 0;
    source.turn = 0;
    for cmds in c.cmds.chunks(BATCH) {
        let last = at.reps[0] as usize;
        K::unpack::<{ MIN_MATCH as u32 }, false>(cmds, c, &mut at, &mut b)?;
        // Checking a whole batch at once costs next to nothing, and nearly
        // all of them pass.
        let n = cmds.len();
        let sums = b.sums(n);
        let room = st.out.len().saturating_sub(SLACK + 16);
        // Long lengths are in the list, not in the totals, which have them as
        // `BIG`. If those are plain, others may still not be, so the bound for
        // both kinds of literals includes them all.
        let long = b.long(&sums);
        let plain = |&[l, _]: &[u8; 2]| match l as usize >= how.shortest {
            true => l as u32,
            false => 0,
        };
        let plain = b.len[..n].iter().map(plain).sum::<u32>() as usize;
        let sure = st.op + sums.total + long <= room
            && lp + plain + long <= c.n_lits
            && source.at + (sums.lits - plain) + long <= source.words.len()
            && sums.nearest > 0
            && sums.farthest as usize <= st.op
            && last.max(2) <= st.op;
        let to = (&mut *rows, &mut *source);
        lp = match (sure, sums.big > 0) {
            (true, false) => copy_batch::<K, true, false>(st, c, how, to, &b, n, lp, last),
            (true, true) => copy_batch::<K, true, true>(st, c, how, to, &b, n, lp, last),
            (false, _) => copy_batch::<K, false, true>(st, c, how, to, &b, n, lp, last),
        }?;
    }
    if at.lens_at != c.n_lens || at.offs_at != c.n_offs || !at.longs.is_empty() {
        return Err(Error::Corrupt);
    }
    st.reps = at.reps;
    let last = at.reps[0] as usize;
    st.careful(c, how, rows, source, &mut lp, [how.tail, 0, 0, last])?;
    if lp != c.n_lits {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// How many sequences ahead of the copying the cache is asked for matches.
const AHEAD: usize = 32;

/// Asks for what match `i` of a batch copies. Its literals go to `at`. Returns
/// where those of the next one go.
#[inline(always)]
fn fetch<K: Kernel>(at: *const u8, b: &Batch, i: usize) -> *const u8 {
    let [ll, ml] = b.len[i];
    let mid = at.wrapping_add(ll as usize);
    K::fetch(mid.wrapping_sub(b.off[i] as usize));
    mid.wrapping_add(ml as usize)
}

/// Runs the first `n` sequences of a batch. `lp` plain literals are used
/// already and `last` is the offset before the batch. With `SURE`, the batch
/// was found to stay clear of the ends of all buffers. Without `LONG`, it has
/// no long lengths. Returns the new `lp`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn copy_batch<K: Kernel, const SURE: bool, const LONG: bool>(
    st: &mut State,
    c: &Chunk,
    how: &How,
    (rows, source): (&mut Rows, &mut Source),
    b: &Batch,
    n: usize,
    mut lp: usize,
    mut last: usize,
) -> Result<usize, Error> {
    // A sequence that ends by here may write SLACK bytes too many.
    let fast_out = st.out.len().saturating_sub(SLACK + 16);
    let mut op = st.op;
    // Copies of its own can stay in registers.
    let mut states = *source.states;
    let mut own = Source {
        states: &mut states,
        ..*source
    };
    let mut base = st.out.as_mut_ptr();
    let mut bigs = b.big.iter();
    let mut there = base.wrapping_add(op).cast_const();
    for i in 0..AHEAD.min(n) {
        there = fetch::<K>(there, b, i);
    }
    for i in 0..n {
        if i + AHEAD < n {
            there = fetch::<K>(there, b, i + AHEAD);
        }
        let [ll, ml] = b.len[i];
        let (mut ll, mut ml) = (ll as usize, ml as usize);
        let off = b.off[i] as usize;
        if LONG && ll.max(ml) == BIG as usize {
            if ll == BIG as usize {
                ll = *bigs.next().ok_or(Error::Corrupt)? as usize;
            }
            if ml == BIG as usize {
                ml = *bigs.next().ok_or(Error::Corrupt)? as usize;
            }
        }
        let mid = op + ll;
        let end = mid + ml;
        if !SURE {
            let enough = if ll < how.shortest {
                own.at + ll <= own.words.len()
            } else {
                lp + ll <= c.n_lits
            };
            if end > fast_out || !enough || op < last.max(2) || off.wrapping_sub(1) >= mid {
                st.op = op;
                st.careful(c, how, rows, &mut own, &mut lp, [ll, ml, off, last])?;
                base = st.out.as_mut_ptr();
                op = end;
                last = off;
                continue;
            }
        }
        // SAFETY: `end + SLACK + 16 <= out.len()`, copies below write at most
        // 32 bytes past `mid` or `end`, and `off <= mid`. Plain literals are
        // read at most 16 bytes past `n_lits`, where SLACK bytes are readable.
        // The output so far reaches `last` and 2 bytes back, and the words
        // last for these literals.
        unsafe {
            let to = base.add(op);
            if ll == 0 {
            } else if ll < how.shortest {
                K::literals(rows, &how.weights, &mut own, to, ll, last);
            } else {
                let from = c.lits.as_ptr().add(lp);
                lp += ll;
                if how.delta {
                    lzdec::copy_deltas(from, to, ll, last);
                } else {
                    let mut i = 0;
                    while i < ll {
                        lzdec::copy16(from.add(i), to.add(i));
                        i += 16;
                    }
                }
            }
            lzdec::copy_match::<K>(base.add(mid), off, ml);
        }
        op = end;
        last = off;
    }
    st.op = op;
    (source.at, source.turn) = (own.at, own.turn);
    *source.states = states;
    Ok(lp)
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use crate::lzdec::x86::V3;
    use std::arch::x86_64::*;

    /// Its argument, but the compiler cannot tell.
    macro_rules! hide {
        ($x:expr) => {{
            let mut x = $x;
            std::arch::asm!(
                "/* {0} */",
                inout(reg) x,
                options(pure, nomem, nostack, preserves_flags),
            );
            x
        }};
    }

    // What the spare rows after the table are for: counts just made, from which
    // those of the half found are read back, and the total after them, ...
    const MADE: usize = ROWS;
    // ... 32 weights for literals, as two factors of four bytes each, ...
    const FACTORS: usize = ROWS + 2;
    // ... what a row adds up to, and 0 to 15.
    const SUM: usize = ROWS + 10;
    const IOTA: usize = ROWS + 11;
    const _: () = assert!(IOTA < ROWS + SPARE);

    /// [`Rows::reset`] compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn reset(rows: &mut Rows) {
        rows.reset();
    }

    /// [`Rows::reset_literals`] compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn reset_literals(rows: &mut Rows, start: &Start) {
        rows.reset_literals(start);
    }

    /// Fills in the spare rows.
    pub(super) fn prepare(rows: &mut Rows, weights: &Weights) {
        let spare = rows.spare();
        spare[1] = Row([TOTAL as u16 as i16; 16]);
        for (i, &k) in weights.iter().enumerate() {
            let [v, w] = WEIGHTS[k as usize & 31].map(|w| w as i16);
            spare[2 + i / 4].0[i % 4 * 4..][..4].copy_from_slice(&[v, v, w, w]);
        }
        spare[SUM - ROWS] = Row([ROW_SUM; 16]);
        spare[IOTA - ROWS] = Row(std::array::from_fn(|i| i as i16));
    }

    #[inline(always)]
    unsafe fn load(p: *const Row) -> __m256i {
        // SAFETY: the caller vouches for `p`; rows are aligned.
        unsafe { _mm256_load_si256(p.cast()) }
    }

    /// Writes the row `q` to `p`, a step of 1/2^`R` closer to `to`.
    #[inline(always)]
    unsafe fn nudge<const R: i32>(p: *mut Row, q: __m256i, to: __m256i) {
        // SAFETY: the caller vouches for `p`, and this is only used in code
        // compiled for x86-64-v3.
        unsafe {
            let step = _mm256_srai_epi16::<R>(_mm256_sub_epi16(to, q));
            _mm256_store_si256(p.cast(), _mm256_add_epi16(q, step));
        }
    }

    /// A half as it is found: twice its value, plus two.
    #[derive(Clone, Copy)]
    struct Found(usize);

    impl Half for Found {
        #[inline(always)]
        fn shl(self, n: u32) -> usize {
            match n {
                0 => self.0 / 2 - 1,
                _ => (self.0 << (n - 1)).wrapping_sub(1 << n),
            }
        }
        #[inline(always)]
        fn is(self, half: usize) -> bool {
            self.0 == 2 * half + 2
        }
    }

    /// Finds the half that state `x` holds among counts `f` and takes it out.
    /// Returns it, and the bare row to learn from.
    ///
    /// # Safety
    /// `rows` must be the whole table and the first entry of `f` be 0.
    #[inline(always)]
    unsafe fn pick(rows: *mut Row, x: &mut u64, f: __m256i) -> (Found, __m256i) {
        // SAFETY: entry 0 is never above the state's count, so `at` is 2 to 32
        // and both reads are inside the first two spare rows. There is nothing
        // in the assembly.
        unsafe {
            let v = *x as u32 & (TOTAL - 1);
            let above = _mm256_cmpgt_epi16(f, _mm256_broadcastw_epi16(_mm_cvtsi32_si128(v as i32)));
            let at = _tzcnt_u32(_mm256_movemask_epi8(above) as u32) as usize;
            let made = rows.add(MADE).cast::<u8>();
            _mm256_store_si256(made.cast(), f);
            let start = made.add(at).sub(2).cast::<u16>().read() as u64;
            let next = made.add(at).cast::<u16>().read() as u64;
            // Hidden, or the compiler packs the states of all lanes in a
            // vector, only to take them apart again.
            *x = hide!((next - start) * (*x >> F_BITS) + v as u64 - start);
            (Found(at), _mm256_and_si256(above, load(rows.add(SUM))))
        }
    }

    /// Decodes half a byte from state `x` with the average of the counted rows
    /// `r`, and lets them learn it.
    ///
    /// # Safety
    /// `rows` must be the whole table and `r` rows in it.
    #[inline(always)]
    unsafe fn half(rows: *mut Row, x: &mut u64, r: [usize; 2]) -> Found {
        // SAFETY: the caller vouches for the rows.
        unsafe {
            let [p, q] = r.map(|r| rows.add(r));
            let (a, b) = (load(p), load(q));
            let (s, to) = pick(rows, x, _mm256_avg_epu16(a, b));
            let to = _mm256_add_epi16(to, load(rows.add(IOTA)));
            nudge::<5>(p, a, to);
            nudge::<6>(q, b, to);
            s
        }
    }

    /// Takes in the next word if `x` is low.
    ///
    /// # Safety
    /// There must be a word at `at`.
    #[inline(always)]
    unsafe fn refill(x: &mut u64, words: *const u32, at: &mut usize) {
        // SAFETY: the caller vouches for the word; the rest is arithmetic. The
        // compiler would compare twice.
        unsafe {
            let more = *x << 32 | u32::from_le(words.add(*at).read_unaligned()) as u64;
            std::arch::asm!(
                "cmp {x}, {low}",
                "cmovb {x}, {more}",
                "adc {at}, 0",
                x = inout(reg) *x,
                at = inout(reg) *at,
                more = in(reg) more,
                low = in(reg) LOW,
                options(pure, nomem, nostack),
            );
        }
    }

    /// Decodes a stream in lanes, from the third byte of each and for as long
    /// as the words are sure to last. Returns how many bytes each lane has
    /// then.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2, LZCNT and POPCNT.
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    pub(super) unsafe fn lanes(
        rows: &mut Rows,
        s: &impl Stream,
        source: &mut Source,
        buf: &mut [u8],
    ) -> usize {
        let q = buf.len() / LANES;
        let rows = rows.as_mut_ptr();
        let buf = buf.as_mut_ptr();
        let words = source.words.as_ptr().cast::<u32>();
        let (mut at, mut x) = (source.at, *source.states);
        let mut t = 2;
        // SAFETY: streams name only rows that exist, `2 <= t < q` keeps the
        // bytes in `buf`, and a step takes at most one word a lane.
        unsafe {
            while t < q && at + LANES <= source.words.len() {
                // First the high halves, then the low ones: they never share a
                // row, so the order does not matter, and the processor finds
                // more to do at once.
                let past = |l: usize| {
                    let p = buf.add(l * q + t);
                    [*p.sub(1), *p.sub(2)]
                };
                let mut high = [Found(0); LANES];
                for l in 0..LANES {
                    high[l] = half(rows, &mut x[l], s.high(l * q + t, past(l)));
                }
                for l in 0..LANES {
                    let i = l * q + t;
                    let low = half(rows, &mut x[l], s.low(i, past(l), high[l]));
                    *buf.add(i) = (high[l].shl(4) + low.shl(0)) as u8;
                    refill(&mut x[l], words, &mut at);
                }
                t += 1;
            }
        }
        (source.at, *source.states) = (at, x);
        t.min(q)
    }

    /// The same as the other [`list_contexts`](super::list_contexts), but eight
    /// commands at a time. Both lists need 16 bytes to spare.
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    pub(super) fn list_contexts(cmds: &[u8], lens: &mut [u8], offs: &mut [u8]) -> [usize; 2] {
        assert!(lens.len() >= 2 * cmds.len() + 16 && offs.len() >= cmds.len() + 16);
        let (eights, rest) = cmds.as_chunks::<8>();
        let (mut n, mut k) = (0, 0);
        // The bytes of `v` that `keep` has ones for go to `list[at]`.
        let put = |list: &mut [u8], at: &mut usize, v: i64, keep: i64| {
            let kept = _pext_u64(v as u64, keep as u64).to_le_bytes();
            debug_assert!(list.len() >= *at + 8);
            // SAFETY: no command adds more than two bytes to `lens` or one to
            // `offs`, so what is left of the lists after `at` is long enough.
            unsafe { list.as_mut_ptr().add(*at).cast::<[u8; 8]>().write(kept) };
            *at += keep.count_ones() as usize / 8;
        };
        // SAFETY: the table has 16 bytes.
        let classes = unsafe { _mm_loadu_si128(LENGTH_CLASS.as_ptr().cast()) };
        let low = _mm_set1_epi8(15);
        for c in eights {
            let c = _mm_cvtsi64_si128(i64::from_le_bytes(*c));
            let high = _mm_and_si128(_mm_srli_epi16::<4>(c), low);
            let ll = _mm_and_si128(high, _mm_set1_epi8(3));
            let ml = _mm_and_si128(c, low);
            let v = _mm_unpacklo_epi8(high, _mm_or_si128(high, _mm_set1_epi8(16)));
            let more = _mm_unpacklo_epi8(
                _mm_cmpeq_epi8(ll, _mm_set1_epi8(lz::LL_MORE as i8)),
                _mm_cmpeq_epi8(ml, _mm_set1_epi8(lz::ML_MORE as i8)),
            );
            put(lens, &mut n, _mm_cvtsi128_si64(v), _mm_cvtsi128_si64(more));
            let (v, more) = (_mm_extract_epi64::<1>(v), _mm_extract_epi64::<1>(more));
            put(lens, &mut n, v, more);
            let v = _mm_or_si128(_mm_slli_epi16::<2>(_mm_shuffle_epi8(classes, ml)), ll);
            let new = _mm_cmpgt_epi8(high, _mm_set1_epi8(11));
            put(offs, &mut k, _mm_cvtsi128_si64(v), _mm_cvtsi128_si64(new));
        }
        let [a, b] = super::list_contexts(rest, &mut lens[n..], &mut offs[k..]);
        [n + a, k + b]
    }

    /// The same as the other [`merge`](super::merge), but eight at a time.
    /// Contexts must be below 32.
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    pub(super) fn merge(to: &mut [u8], contexts: &[u8], a: &[u8], b: &[u8]) {
        const { assert!(OF_MATCH == 16) };
        let (eights, rest) = to.as_chunks_mut::<8>();
        let (all, others) = contexts.split_at(8 * eights.len());
        let (mut i, mut k) = (0, 0);
        let word = |list: &[u8], at: usize| match list.get(at..at + 8) {
            Some(w) => u64::from_le_bytes(w.try_into().unwrap()),
            None => 0,
        };
        for (to, c) in eights.iter_mut().zip(all.as_chunks::<8>().0) {
            let of_match = (u64::from_le_bytes(*c) >> 4 & 0x0101_0101_0101_0101) * 255;
            let bytes = _pdep_u64(word(a, i), !of_match) | _pdep_u64(word(b, k), of_match);
            *to = bytes.to_le_bytes();
            let n = of_match.count_ones() as usize / 8;
            (i, k) = (i + 8 - n, k + n);
        }
        super::merge(rest, others, &a[i..], &b[k..]);
    }

    impl Kernel for V3 {
        #[inline(always)]
        fn fetch(p: *const u8) {
            // SAFETY: any address will do.
            unsafe { _mm_prefetch::<_MM_HINT_T0>(p.cast()) };
        }

        /// The weights are those given to [`prepare`].
        #[inline(always)]
        unsafe fn literals(
            rows: &mut Rows,
            _: &Weights,
            source: &mut Source,
            to: *mut u8,
            n: usize,
            last: usize,
        ) {
            let rows = rows.as_mut_ptr();
            // SAFETY: the caller vouches for the bytes and words.
            unsafe {
                // The last byte and the one before. Only their high halves have
                // to be right, and waiting for the low ones would take longer.
                let p2 = *to.sub(1);
                let mut past = (literal::<true>(rows, source, to, last, p2), p2);
                for i in 1..n {
                    let high = literal::<false>(rows, source, to.add(i), last, past.1);
                    past = (high, past.0);
                }
            }
        }
    }

    /// Decodes one literal to `to`, given the most recent offset and the byte
    /// near it that [`literal_high`] asks for. Returns its high half times 16.
    ///
    /// # Safety
    /// As for [`Kernel::literals`].
    #[inline(always)]
    unsafe fn literal<const FIRST: bool>(
        rows: *mut Row,
        source: &mut Source,
        to: *mut u8,
        last: usize,
        near: u8,
    ) -> u8 {
        // SAFETY: the caller vouches for the bytes and words, and the rows
        // named by a literal's contexts exist.
        unsafe {
            let like = *to.sub(last);
            let x = source.states.get_unchecked_mut(source.turn % LANES);
            source.turn = (source.turn + 1) % LANES;
            let mut y = *x;
            let high = half(rows, &mut y, literal_high(near, like, FIRST));
            let [p, q] = literal_low(like, FIRST, high).map(|r| rows.add(r));
            let (a, b) = (load(p), load(q));
            let k = rows.add(FACTORS).cast::<u8>().add(weight(FIRST, 0) * 8);
            let k = k.add(high.shl(3)).cast::<i32>();
            let a_part = _mm256_mulhi_epu16(a, _mm256_set1_epi32(*k));
            let b_part = _mm256_mulhi_epu16(b, _mm256_set1_epi32(*k.add(1)));
            let f = _mm256_add_epi16(_mm256_add_epi16(a_part, load(rows.add(IOTA))), b_part);
            let (low, to_bare) = pick(rows, &mut y, f);
            nudge::<5>(p, a, to_bare);
            nudge::<6>(q, b, to_bare);
            refill(&mut y, source.words.as_ptr().cast(), &mut source.at);
            *x = y;
            *to = (high.shl(4) + low.shl(0)) as u8;
            high.shl(4) as u8
        }
    }
}
