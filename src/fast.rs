//! The parser of level 2, built for speed: one candidate per position.
//!
//! Its time goes to waiting for table entries and candidates, and to guessing
//! wrong about them. So positions are taken in pairs and what the next pair
//! needs is fetched while this one is judged, and the table is small enough
//! that it and nearly all candidates are in the first two levels of cache.
//! What can make a match better sits behind branches that are rarely taken:
//! the CPU then goes on with the next search before it knows the answer.

use crate::dict;
use crate::lz::FIRST_REPS;
use crate::lzenc::Sink;
use crate::parse::Bytes;
use std::hint::select_unpredictable;

/// The table has `1 << LOG` positions, which take 64 KiB.
const LOG: u32 = 14;
/// The same for blocks of up to [`SHORT`] bytes, where clearing a large table
/// would take longer than all the rest.
const SHORT_LOG: u32 = 12;
const SHORT: usize = 1 << 13;
/// How many bits of the text go into a hash: seven bytes. With fewer there
/// would be more matches, but short ones that save little and take as long as
/// any.
const OF: u32 = 56;
/// The same for inputs of up to [`PIECE`] bytes, which have fewer long matches.
const OF_PIECE: u32 = 40;
const PIECE: usize = 1 << 17;
/// The table for blocks after the dictionary, and how it starts.
const AFTER_LOG: u32 = 13;
static AFTER: dict::Table<u32> = dict::Table::new();
/// The table for blocks that follow each other, if they may refer to more than 64
/// KiB.
const LINKED_LOG: u32 = 15;
/// Pairs move one byte further apart for every so many without a match.
const SKIP: usize = 128;
/// The search stops this far from the end of the block, where it can still
/// read whole vectors.
const END: usize = 48;
/// What empty table slots hold. A real position needs no check that there is
/// one, and from here on eight bytes may be read before it.
const FIRST: usize = 8;

/// Positions by the hash of the low `OF` bits there.
struct Table<'a, const LOG: u32, const OF: u32> {
    slots: &'a mut [u32],
}

impl<const LOG: u32, const OF: u32> Table<'_, LOG, OF> {
    #[inline(always)]
    fn hash(&self, v: u64) -> usize {
        // Only the low `OF` bits of `v` reach the product.
        (v.wrapping_mul(0x9E37_79B1_85EB_CA87 << (64 - OF)) >> (64 - LOG)) as usize
    }

    /// # Safety
    /// `h` must come from `hash`.
    #[inline(always)]
    unsafe fn get(&self, h: usize) -> usize {
        debug_assert!(h < self.slots.len());
        // SAFETY: a hash is below `1 << LOG`, the number of slots.
        unsafe { *self.slots.get_unchecked(h) as usize }
    }

    /// # Safety
    /// As for `get`.
    #[inline(always)]
    unsafe fn set(&mut self, h: usize, pos: usize) {
        debug_assert!(h < self.slots.len());
        // SAFETY: as for `get`.
        unsafe { *self.slots.get_unchecked_mut(h) = pos as u32 }
    }
}

/// Adds `from..to` to a table with hashes of [`OF_PIECE`] bits.
fn add<const LOG: u32>(slots: &mut [u32], s: Bytes, from: usize, to: usize) {
    let mut t = Table::<LOG, OF_PIECE> { slots };
    for i in from..to.min(s.0.len().saturating_sub(7)) {
        // SAFETY: there are 8 bytes at `i`, and the hash goes to the table that
        // made it.
        unsafe { t.set(t.hash(s.u64(i)), i) };
    }
}

pub(crate) struct Fast {
    slots: Vec<u32>,
    linked: bool,
    fast_x86: bool,
}

impl Fast {
    pub(crate) fn new() -> Self {
        Fast {
            slots: Vec::new(),
            linked: false,
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// See `Parser::link`.
    pub(crate) fn link(&mut self, log: u32) {
        self.linked = true;
        let log = if log > 16 { LINKED_LOG } else { LOG };
        self.slots.clear();
        self.slots.resize(1 << log, FIRST as u32);
        self.add(Bytes(dict::text()), FIRST, dict::LEN - 8);
    }

    /// See `Parser::slide`.
    pub(crate) fn slide(&mut self, by: usize) {
        for e in &mut self.slots {
            *e = e.saturating_sub(by as u32).max(FIRST as u32);
        }
    }

    /// Adds positions to the table for blocks that follow each other.
    fn add(&mut self, s: Bytes, from: usize, to: usize) {
        if self.slots.len() == 1 << LOG {
            add::<LOG>(&mut self.slots, s, from, to);
        } else {
            add::<LINKED_LOG>(&mut self.slots, s, from, to);
        }
    }

    /// The input must have at least 64 bytes.
    pub(crate) fn run(&mut self, out: &mut Sink) {
        if self.linked {
            // The last positions of the block before.
            self.add(Bytes(out.src), out.at() - 8, out.at());
            if self.slots.len() == 1 << LOG {
                self.go::<LOG, OF_PIECE>(out);
            } else {
                self.go::<LINKED_LOG, OF_PIECE>(out);
            }
        } else if out.at() > 0 {
            self.slots.clear();
            self.slots.extend_from_slice(AFTER.get(|text| {
                let mut slots = vec![FIRST as u32; 1 << AFTER_LOG];
                add::<AFTER_LOG>(&mut slots, Bytes(text), FIRST, text.len() - 8);
                slots
            }));
            self.go::<AFTER_LOG, OF_PIECE>(out);
        } else if out.src.len() <= SHORT {
            self.run_with::<SHORT_LOG, OF_PIECE>(out);
        } else if out.src.len() <= PIECE {
            self.run_with::<LOG, OF_PIECE>(out);
        } else {
            self.run_with::<LOG, OF>(out);
        }
    }

    #[inline(always)]
    fn run_with<const LOG: u32, const OF: u32>(&mut self, out: &mut Sink) {
        self.slots.clear();
        self.slots.resize(1 << LOG, FIRST as u32);
        self.go::<LOG, OF>(out);
    }

    #[inline(always)]
    fn go<const LOG: u32, const OF: u32>(&mut self, out: &mut Sink) {
        let mut t = Table::<LOG, OF> {
            slots: &mut self.slots,
        };
        let i = match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { search_x86(out, &mut t) },
            // SAFETY: this asks nothing of the CPU.
            _ => unsafe { search::<LOG, OF, false>(out, &mut t) },
        };
        rest(out, &mut t, i);
    }
}

/// [`search`] compiled for x86-64-v3.
///
/// # Safety
/// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
#[inline(never)]
unsafe fn search_x86<const LOG: u32, const OF: u32>(
    out: &mut Sink,
    t: &mut Table<LOG, OF>,
) -> usize {
    // SAFETY: as the caller promises.
    unsafe { search::<LOG, OF, true>(out, t) }
}

/// How many of the 32 bytes at `a` equal those at `b`, up to the first that
/// does not. With `V3`, for CPUs with AVX2.
///
/// # Safety
/// `a < b` and `b + 32 <= len`, and the CPU must have what `V3` says.
#[inline(always)]
unsafe fn same<const V3: bool>(s: Bytes, a: usize, b: usize) -> usize {
    debug_assert!(a < b && b + 32 <= s.0.len());
    #[cfg(target_arch = "x86_64")]
    if V3 {
        use std::arch::x86_64::*;
        // SAFETY: as the caller promises.
        let mask = unsafe {
            let p = s.0.as_ptr();
            let x = _mm256_loadu_si256(p.add(a).cast());
            let y = _mm256_loadu_si256(p.add(b).cast());
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(x, y)) as u32
        };
        // The same as counting trailing ones, in a way that stays out of
        // vector registers.
        return mask.wrapping_add(1).trailing_zeros() as usize;
    }
    // SAFETY: as the caller promises.
    unsafe { s.common32(a, b) as usize }
}

/// The length of a match that is at least 32 bytes long.
#[cold]
fn longer(s: Bytes, a: usize, b: usize) -> usize {
    32 + s.common(a + 32, b + 32)
}

/// Finds matches up to [`END`] bytes before the end of the block. Returns
/// where to go on. With `V3`, for CPUs with AVX2.
///
/// # Safety
/// The CPU must have what `V3` says.
#[inline(always)]
unsafe fn search<const LOG: u32, const OF: u32, const V3: bool>(
    out: &mut Sink,
    t: &mut Table<LOG, OF>,
) -> usize {
    let s = Bytes(out.src);
    let limit = s.0.len() - END;
    // Where the chunk or the search ends. A match can start one byte later, and
    // the literals before it have to fit.
    let stop_at = |i: usize, more: usize| limit.min(i + more - 1);
    let (mut r0, mut r1) = (FIRST_REPS[0] as usize, FIRST_REPS[1] as usize);
    // The end of the last match.
    let mut anchor = out.at();
    let mut i = anchor.max(FIRST + 1);
    // SAFETY: `i` and `i + 1` are below `stop`, and `j` is at most `stop`,
    // which is at most `limit`. So there are END bytes to read from each. The
    // most that is read are 32 at `at + 1`, where `at` is one of them, and 4
    // before `at + 34`. Candidates and what the recent offsets point to are at
    // least FIRST, and before the position they are compared with. Hashes go
    // to the table that made them.
    //
    // What the cursor asks for: a search starts below `stop - 2`, and at least
    // 4 bytes after the one before, so there is at most a sequence for each 4
    // bytes that `more_at` allowed; and a match starts at `stop + 1` at the
    // latest, so its literals are within what was allowed, too.
    unsafe {
        let w = out.cursor();
        let from = anchor;
        let (mut w, more) = out.more_at(w, &mut anchor, from);
        let mut stop = stop_at(from, more);
        'block: while i + 2 < stop {
            let mut step = 2;
            let mut next = (i + SKIP).min(stop - 2);
            let mut h0 = t.hash(s.u64(i));
            let mut h1 = t.hash(s.u64(i + 1));
            let mut c = t.get(h0);
            // Looks at `i` and `i + 1`, and with the last offset at `j`, where
            // the next pair begins. Finds a match, whether it has the last
            // offset, and a candidate for the byte after its start.
            let (mut at, mut from, again, next_from) = 'found: loop {
                loop {
                    let j = i + step;
                    let v = s.u64(j);
                    t.set(h0, i);
                    if s.u32(j - r0) == v as u32 {
                        t.set(h1, i + 1);
                        break 'found (j, j - r0, true, j - r0 + 1);
                    }
                    if s.u32(c) == s.u32(i) {
                        let d = t.get(h1);
                        t.set(h1, i + 1);
                        break 'found (i, c, false, d);
                    }
                    c = t.get(h1);
                    t.set(h1, i + 1);
                    let h2 = t.hash(v);
                    if s.u32(c) == s.u32(i + 1) {
                        let h2 = t.hash(s.u64(i + 2));
                        let d = t.get(h2);
                        t.set(h2, i + 2);
                        break 'found (i + 1, c, false, d);
                    }
                    c = t.get(h2);
                    h0 = h2;
                    h1 = t.hash(s.u64(j + 1));
                    i = j;
                    if i >= next {
                        if i + step >= stop {
                            break;
                        }
                        step += 1;
                        next = (next + SKIP).min(stop - step);
                    }
                }
                if i + step >= limit {
                    break 'block;
                }
                let more;
                (w, more) = out.more_at(w, &mut anchor, i);
                stop = stop_at(i, more);
                next = i;
            };
            let mut len = same::<V3>(s, from, at);
            if len == 32 {
                len = longer(s, from, at);
            } else if s.u32(next_from + len - 3) == s.u32(at + len - 2) {
                // The match a byte later goes further, if it is one.
                let l = same::<V3>(s, next_from, at + 1);
                if l > len {
                    at += 1;
                    from = next_from;
                    len = l;
                    if len == 32 {
                        len = longer(s, from, at);
                    }
                }
            }
            let differ = s.u64(at - 8) ^ s.u64(from - 8);
            let back = ((differ | 1).leading_zeros() as usize / 8).min(at - anchor);
            let (ll, ml, off) = (at - back - anchor, len + back, at - from);
            if again {
                w = out.seq_at(w, anchor, ll, ml, off as u32, 0);
            } else {
                let kind = select_unpredictable(off == r1, 1, 3);
                w = out.seq_at(w, anchor, ll, ml, off as u32, kind);
                (r0, r1) = (off, r0);
            }
            i = at + len;
            anchor = i;
            if i + 2 >= stop {
                if i + 2 >= limit {
                    break;
                }
                let more;
                (w, more) = out.more_at(w, &mut anchor, i);
                stop = stop_at(i, more);
            }
            t.set(t.hash(s.u64(at + 2)), at + 2);
            t.set(t.hash(s.u64(i - 2)), i - 2);
            // Matches often resume at the second offset right away.
            while s.u32(i) == s.u32(i - r1) {
                let len = 4 + s.common(i + 4 - r1, i + 4);
                t.set(t.hash(s.u64(i)), i);
                (r0, r1) = (r1, r0);
                w = out.seq_at(w, i, 0, len, r0 as u32, 1);
                i += len;
                anchor = i;
                if i + 2 >= stop {
                    if i + 2 >= limit {
                        break 'block;
                    }
                    let more;
                    (w, more) = out.more_at(w, &mut anchor, i);
                    stop = stop_at(i, more);
                }
            }
        }
        out.leave(w, anchor, [r0 as u32, r1 as u32]);
    }
    i
}

/// The same for the last bytes of the block, one position at a time. With room
/// after the block, the last match starts 4 bytes before its end, and one that goes on
/// after that is cut.
#[inline(never)]
fn rest<const LOG: u32, const OF: u32>(out: &mut Sink, t: &mut Table<LOG, OF>, mut i: usize) {
    let (s, n) = (Bytes(out.text), out.src.len());
    let left = if s.0.len() > n { 4 } else { 8 };
    while i + left < n {
        let rep = out.reps()[0] as usize;
        // SAFETY: there are 9 bytes at `i`. Candidates and `i - rep` are as in
        // `search`. The hash goes to the table that made it.
        let (at, off) = unsafe {
            let v = s.u64(i);
            let h = t.hash(v);
            let c = t.get(h);
            t.set(h, i);
            if s.u32(i + 1 - rep) == (v >> 8) as u32 {
                (i + 1, rep)
            } else if s.u32(c) == v as u32 {
                (i, i - c)
            } else {
                i += 1;
                continue;
            }
        };
        let len = (4 + s.common(at + 4 - off, at + 4)).min(n - at);
        let back = s.common_before(at, off, out.at());
        out.seq(at - back, len + back, off as u32);
        i = at + len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lzdec::Decoder;
    use crate::lzenc::Encoder;
    use crate::testrng::Rng;

    /// The literals a chunk can hold, and four times its sequences.
    const CHUNK: usize = crate::lz::CHUNK / 2;

    /// Level 2 with and without the code for newer CPUs, and a decoder.
    struct Pair(Encoder, Encoder, Decoder);

    impl Pair {
        fn new() -> Self {
            Pair(Encoder::new(2), Encoder::new(2).plain(), Decoder::default())
        }

        /// Checks that both write the same and that it decodes. Returns the
        /// coded size.
        fn check(&mut self, src: &[u8], what: &str) -> usize {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            let shrank = self.0.encode(&mut a, src, 0, src.len());
            assert_eq!(self.1.encode(&mut b, src, 0, src.len()), shrank, "{what}");
            assert!(a == b, "{what}");
            if !shrank {
                return src.len();
            }
            let mut out = vec![0; src.len()];
            self.2
                .decode(&mut out, 0, &a)
                .unwrap_or_else(|_| panic!("{what}"));
            assert!(out == src, "{what}");
            a.len()
        }
    }

    fn noise(r: &mut Rng, n: usize) -> Vec<u8> {
        (0..n).map(|_| r.next() as u8).collect()
    }

    /// Text of a few words, cut anywhere.
    fn text(r: &mut Rng, n: usize) -> Vec<u8> {
        let words: [&[u8]; 6] = [b"table ", b"of ", b"positions", b", ", b"0123", b"\n"];
        let mut t = Vec::new();
        while t.len() < n {
            t.extend_from_slice(words[r.below(6) as usize]);
        }
        t.truncate(n);
        t
    }

    #[test]
    fn every_short_length() {
        let mut r = Rng::new(21);
        let mut p = Pair::new();
        for n in (0..300).chain(SHORT - 3..SHORT + 4) {
            p.check(&text(&mut r, n), &format!("text {n}"));
            p.check(&vec![b'x'; n], &format!("run {n}"));
            p.check(&noise(&mut r, n), &format!("noise {n}"));
            let mut half = noise(&mut r, n);
            half.copy_within(..n / 2, n - n / 2);
            p.check(&half, &format!("half {n}"));
        }
    }

    /// Matches that begin or end around the end of a chunk or of the block.
    #[test]
    fn chunk_borders() {
        let mut r = Rng::new(22);
        let mut p = Pair::new();
        let base = noise(&mut r, 2 * CHUNK + 1000);
        for at in (CHUNK - 40..CHUNK + 8).chain(2 * CHUNK - 40..2 * CHUNK + 8) {
            for (len, more) in [(7, 200), (7, 49), (20, 200), (20, 60)] {
                let mut src = base[..at + more].to_vec();
                // Something to find in the noise, so that the search does not
                // skip much when it gets to `at`.
                src[at - 9000..at - 100].fill(0);
                // Two candidates, of which the second goes further.
                src.copy_within(at - 95..at - 95 + len, at);
                src.copy_within(at - 94..at - 95 + len, at - 60);
                src.copy_within(at - 60..at - 60 + 2 * len, at + 1);
                let n = p.check(&src, &format!("match of {len} at {at}"));
                assert!(n < src.len() - 4000);
            }
            for more in [0, 1, 2, 3, 47, 48, 49, 100] {
                let mut src = base[..at + more].to_vec();
                src[at - 9000..at].fill(b'x');
                let n = p.check(&src, &format!("run up to {at}, then {more}"));
                assert!(n < src.len() - 4000);
            }
        }
    }

    /// As many sequences as a chunk can hold: matches of four bytes and no
    /// literals, which take turns with two offsets.
    #[test]
    fn full_chunks() {
        let mut r = Rng::new(23);
        let mut p = Pair::new();
        // Even groups of four bytes repeat after `a` bytes and never equal
        // what is `b` bytes before them. For odd groups it is the reverse.
        let (a, b) = (8 * 101, 8 * 113);
        let group = |k: usize| match k % 2 {
            0 => [0, 1, 2, 3].map(|x| (k / 2 % 101 + 7 * x) as u8),
            _ => [0, 1, 2, 3].map(|x| 128 + (k / 2 % 113 + 3 * x) as u8 % 128),
        };
        for lead in [2000, 2001, 2002, 2003] {
            let mut src = noise(&mut r, lead);
            // Makes these the last two offsets.
            for off in [a, b] {
                let from = src.len() - off;
                src.extend_from_within(from..from + 400);
            }
            src.extend((0..3 * CHUNK / 4).flat_map(group));
            let n = p.check(&src, &format!("lead {lead}"));
            assert!(n < lead + 12_000, "{n}");
        }
        // One run, over several chunks.
        for n in [CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK + 17] {
            assert!(p.check(&vec![0; n], &format!("run of {n}")) < 100);
        }
        let n = 3 * CHUNK + 17;
        assert_eq!(p.check(&noise(&mut r, n), "noise"), n);
    }
}
