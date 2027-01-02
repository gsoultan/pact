//! Finds every useful match at every position, for the high levels.
//!
//! The suffixes of a block, sorted, form a tree: an interval of the sorted
//! list holds the suffixes that share their first `k` bytes, and smaller
//! intervals inside it hold those that share more. Going up from a position's
//! suffix, each interval is a match length, and the suffix that last came by
//! is its nearest occurrence. Positions are visited in order and every
//! interval on the way up is marked with the position, so each visit finds
//! the nearest match of each length. The method is that of the "lcpit" match
//! finder of wimlib by Eric Biggers.
//!
//! For level 8 the tree covers only a window of the block, which takes less
//! memory. When all its positions are visited it moves on by half its size: the
//! half that stays is sorted again with the next, and marked as it was. What is
//! further back is found through a table of hashes, which knows one place for
//! each.

use crate::bwt::{DEPTH, Sorter, ask, prefetch};
use crate::dict;

/// Lengths are kept in the bits above those of positions; longer matches are
/// measured when they are found.
const POS_BITS: u32 = 26;
const POS: u32 = (1 << POS_BITS) - 1;
pub(crate) const MAX_LEN: u32 = u32::MAX >> POS_BITS;
const _: () = assert!(MAX_LEN as usize <= DEPTH);

/// A match: how far back it starts, and above that its length.
#[derive(Clone, Copy, Default)]
#[repr(transparent)]
pub(crate) struct Match(pub(crate) u32);

impl Match {
    #[inline(always)]
    pub(crate) const fn new(len: u32, off: u32) -> Match {
        debug_assert!(len <= MAX_LEN && off <= POS);
        Match(len << POS_BITS | off)
    }
    #[inline(always)]
    pub(crate) fn len(self) -> u32 {
        self.0 >> POS_BITS
    }
    #[inline(always)]
    pub(crate) fn off(self) -> u32 {
        self.0 & POS
    }
}

/// The tree of a part of the block: the window. It moves on in steps, and each
/// time the part before the new positions is sorted again, so they find
/// matches there too. Kept between blocks for its memory.
#[derive(Default)]
pub(crate) struct Finder {
    sorter: Sorter,
    /// An interval's parent and the parent's length, or once visited, the
    /// last position that came by. All positions here are in the window.
    intervals: Vec<u32>,
    /// A position's smallest interval, or once visited, the interval that
    /// this position was last seen in.
    leaves: Vec<u32>,
    /// Positions that have the same [`MAX_LEN`] bytes as one before them, and
    /// how far back the last of those is. Each goes to the slot with the lowest
    /// bits of its number, where a later one may take its place. Empty slots
    /// have 0 for both.
    alike: Vec<[u32; 2]>,
    /// The last positions before the window by hashes of their first
    /// [`FAR_MIN`] bytes, plus 1.
    far: Vec<u32>,
    far_log: u32,
    /// How far back the last of them are that were found for the positions from
    /// the next one on, or 0.
    found: [usize; FAR_STEP],
    /// Where the block starts in what it is given: behind nothing or the dictionary.
    from: usize,
    /// How many positions the window has at most. It moves on by half of that.
    window: usize,
    /// Where the window starts in the block.
    base: usize,
    next: usize,
    /// How many positions there are to visit.
    end: usize,
    /// How far ahead visits have been followed, by position.
    hints: [u32; RING],
}

/// Bytes after the last position of a window that are sorted with it, so that
/// matches there have their full length.
const AFTER: usize = MAX_LEN as usize + 1;
/// Positions before the window are found by this many bytes.
const FAR_MIN: usize = 8;
/// Only one in so many positions before the window is known, so that those further
/// back have a place too. A match covers one of them soon after it starts.
const FAR_STEP: usize = 8;

/// How far ahead memory is asked for.
const AHEAD: usize = 12;
/// Steps up the tree asked for before a visit, and positions between them.
const HOPS: usize = 6;
const LEAD: usize = 4;

const RING: usize = 32;

/// The most slots for positions that are like others. There may be more of
/// those, but the older ones are hardly ever missed.
const ALIKE: usize = 1 << 22;

impl Finder {
    /// Prepares for the positions of `s` from `from` on, with a window of at most
    /// `window` positions, or all of them if the dictionary is before those.
    /// Matches shorter than `min` are left out.
    pub(crate) fn start(&mut self, s: &[u8], from: usize, min: u32, window: usize) {
        self.from = from;
        let s = &s[from..];
        let window = match from {
            0 => window,
            _ => window.max(s.len()),
        };
        assert!(s.len() <= 1 << POS_BITS);
        self.window = window;
        let window = window.min(s.len());
        let n = (window + AFTER).min(s.len());
        if self.intervals.len() < n {
            self.intervals.resize(n, 0);
            self.leaves.resize(n, 0);
        }
        self.far.clear();
        if s.len() > window {
            self.far_log = (window.ilog2() - 1).clamp(4, 22);
            self.found = [0; FAR_STEP];
            self.far.resize(1 << self.far_log, 0);
        }
        // Programs need about one slot for 16 positions.
        self.alike.clear();
        self.alike
            .resize((window / 16).next_power_of_two().min(ALIKE), [0; 2]);
        self.load(s, 0, 0, min);
    }

    /// Moves the window on once all its positions were visited.
    #[cold]
    fn advance(&mut self, s: &[u8], min: u32) {
        let step = self.window / 2;
        let keep = self.end - step;
        for p in (self.base..self.base + step).step_by(FAR_STEP) {
            let h = self.far_slot(s, p);
            self.far[h] = p as u32 + 1;
        }
        self.load(s, self.base + step, keep, min);
    }

    fn far_slot(&self, s: &[u8], p: usize) -> usize {
        let v = u64::from_le_bytes(s[p..p + FAR_MIN].try_into().unwrap());
        (v.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - self.far_log)) as usize
    }

    /// Sorts the window from `base` on. Its first `seen` positions were
    /// visited before.
    fn load(&mut self, s: &[u8], base: usize, seen: usize, min: u32) {
        let window = self.window;
        let s = &s[base..];
        self.base = base;
        self.next = seen;
        self.end = window.min(s.len());
        self.hints = [0; RING];
        let n = (window + AFTER).min(s.len());
        let sa = &mut self.intervals[..n];
        self.sorter.run(&s[..n], sa, &mut self.leaves);
        tree(&s[..n], sa, &mut self.leaves[..n], min);
        self.revisit(seen);
    }

    /// Brings the tree to the state it has after visits to the first `n`
    /// positions. From the last one down, each interval is marked just once.
    fn revisit(&mut self, n: usize) {
        let (iv, lv) = (&mut self.intervals[..], &mut self.leaves[..]);
        for p in (0..n).rev() {
            if let Some(q) = p.checked_sub(AHEAD) {
                prefetch(iv, (lv[q] & POS) as usize);
            }
            let mut here = lv[p];
            if p == 0 {
                // It stays out of the tree; see `visit`.
                lv[0] = 0;
                break;
            }
            let mut up;
            loop {
                up = iv[(here & POS) as usize];
                if up & !POS == 0 {
                    break;
                }
                iv[(here & POS) as usize] = p as u32;
                here = up;
            }
            if up == 0 {
                if here != 0 {
                    iv[(here & POS) as usize] = p as u32;
                }
                here = 0;
            }
            lv[p] = here;
        }
    }

    /// Visits the next position as `visit` does, moving the window on first if
    /// needed. Adds a match that starts before the window if that is longer.
    ///
    /// # Safety
    /// There must be a next position in the block `s`, the one given at the
    /// start, and `out` must have room for a match of each length up to
    /// [`MAX_LEN`].
    #[inline(always)]
    pub(crate) unsafe fn matches(&mut self, s: &[u8], out: &mut [Match], min: u32) -> usize {
        if self.next == self.end {
            self.advance(s, min);
        }
        let at = self.base + self.next;
        // SAFETY: as the caller promises, and there is a next position.
        let mut n = unsafe { self.visit(out) };
        if self.from > 0 {
            let longest = if n > 0 { out[0].len() } else { 0 };
            let index = dict::Index::get();
            let least = (longest + 1).max(min) as usize;
            if let Some([len, off]) = index.find(s, self.from + at, least, MAX_LEN as usize) {
                // SAFETY: there is room for a match of each length, and none
                // yet is as long as this one.
                unsafe { put_first(out, n, Match::new(len as u32, off as u32)) };
                n += 1;
            }
            return n;
        }
        if self.base > 0 && at + 64 <= s.len() {
            if at + 64 + 16 <= s.len() {
                let h = self.far_slot(s, at + 16);
                prefetch(&self.far, h);
            }
            let q = at + FAR_STEP - 1;
            let p = self.far[self.far_slot(s, q)] as usize;
            self.found[q % FAR_STEP] = if p > 0 { q + 1 - p } else { 0 };
            let longest = if n > 0 { out[0].len() } else { 0 };
            if longest < MAX_LEN {
                let (mut best, mut best_off) = (longest.max(FAR_MIN as u32 - 1), 0);
                for off in self.found {
                    if off == 0 || off > at || off == best_off {
                        continue;
                    }
                    let end = best as usize;
                    if s[at - off + end] != s[at + end] {
                        continue;
                    }
                    let same = s[at - off..].iter().zip(&s[at..]).take(MAX_LEN as usize);
                    let len = same.take_while(|(a, b)| a == b).count() as u32;
                    if len > best {
                        (best, best_off) = (len, off);
                    }
                }
                if best_off > 0 {
                    // SAFETY: there is room for a match of each length, and
                    // none found yet is as long as this one.
                    unsafe { put_first(out, n, Match::new(best, best_off as u32)) };
                    n += 1;
                }
            }
        }
        n
    }

    /// Notes the matches `found` at the position last visited, for
    /// [`older`](Self::older).
    #[inline(always)]
    pub(crate) fn note(&mut self, found: &[Match]) {
        if let Some(m) = found.first()
            && m.len() == MAX_LEN
        {
            let at = self.from + self.base + self.next - 1;
            let slot = at & (self.alike.len() - 1);
            self.alike[slot] = [at as u32, m.off()];
        }
    }

    /// How far before `at` in the block, which was visited, the last position with the same
    /// [`MAX_LEN`] bytes is, or 0 if there is none or that is forgotten.
    #[inline(always)]
    pub(crate) fn older(&self, at: usize) -> usize {
        let [p, off] = self.alike[at & (self.alike.len() - 1)];
        if p as usize == at { off as usize } else { 0 }
    }

    /// Visits the next position and writes its matches to `out`, longest
    /// first, each nearer than the one before. Returns how many there are.
    ///
    /// # Safety
    /// The window must have a position `next`, and `out` have room for a match
    /// of each length up to [`MAX_LEN`].
    #[inline(always)]
    pub(crate) unsafe fn visit(&mut self, out: &mut [Match]) -> usize {
        let now = self.next;
        self.next += 1;
        let (iv, lv) = (&mut self.intervals[..], &mut self.leaves[..]);
        debug_assert!(now < lv.len());
        // SAFETY: the tree holds only positions and interval numbers, all
        // below the length of both arrays.
        unsafe {
            // The way up is a chain of cache misses. Follow it for coming
            // positions a step at a time, asking for the next one.
            for k in 1..HOPS {
                let hint = &mut self.hints[(now + k * LEAD) % RING];
                let at = (*hint & POS) as usize;
                let to = if *hint & !POS != 0 {
                    *iv.get_unchecked(at)
                } else {
                    *lv.get_unchecked(at)
                };
                let line = if to & !POS != 0 {
                    iv.as_ptr()
                } else {
                    lv.as_ptr()
                };
                ask(line.wrapping_add((to & POS) as usize));
                *hint = to;
            }
            if now + HOPS * LEAD < self.end {
                let leaf = lv[now + HOPS * LEAD];
                self.hints[(now + HOPS * LEAD) % RING] = leaf;
                ask(iv.as_ptr().wrapping_add((leaf & POS) as usize));
            }
            let mut here = std::mem::replace(lv.get_unchecked_mut(now), 0);
            if now == 0 {
                // 0 stands for no position, so this one stays out of the
                // tree and nothing matches it.
                return 0;
            }
            // Intervals nobody came by yet have no match.
            let mut up;
            loop {
                up = *iv.get_unchecked((here & POS) as usize);
                if up & !POS == 0 {
                    break;
                }
                *iv.get_unchecked_mut((here & POS) as usize) = now as u32;
                here = up;
            }
            if up == 0 {
                if here != 0 {
                    *iv.get_unchecked_mut((here & POS) as usize) = now as u32;
                }
                return 0;
            }
            let mut from = up;
            let mut n = 0;
            loop {
                loop {
                    up = *lv.get_unchecked(from as usize);
                    if up <= here {
                        break;
                    }
                    from = *iv.get_unchecked((up & POS) as usize);
                }
                *iv.get_unchecked_mut((here & POS) as usize) = now as u32;
                *lv.get_unchecked_mut(from as usize) = here;
                *out.get_unchecked_mut(n) = Match((here & !POS) + (now as u32 - from));
                n += 1;
                if up == 0 {
                    return n;
                }
                here = up;
                from = *iv.get_unchecked((here & POS) as usize);
            }
        }
    }
}

/// Puts `m` in front of the first `n` of `out`.
///
/// # Safety
/// There must be room for one more.
#[inline(always)]
unsafe fn put_first(out: &mut [Match], n: usize, m: Match) {
    debug_assert!(n < out.len());
    // SAFETY: as the caller promises.
    unsafe {
        let o = out.as_mut_ptr();
        std::ptr::copy(o, o.add(1), n);
        *o = m;
    }
}

/// The first 64 bytes of a suffix, with zeros after its end.
#[inline(always)]
fn front(s: &[u8], p: usize) -> [[u8; 32]; 2] {
    let mut end = [0; 64];
    let b: &[u8; 64] = match s.get(p..p + 64) {
        Some(b) => b.try_into().unwrap(),
        None => {
            end[..s.len() - p].copy_from_slice(&s[p..]);
            &end
        }
    };
    [b[..32].try_into().unwrap(), b[32..].try_into().unwrap()]
}

/// How many bytes two of those have in common.
#[inline(always)]
fn shared(a: &[[u8; 32]; 2], b: &[[u8; 32]; 2]) -> u32 {
    let same = |a: &[u8; 32], b: &[u8; 32]| {
        let mut same = 0u32;
        for i in 0..32 {
            same |= ((a[i] == b[i]) as u32) << i;
        }
        same as u64
    };
    (same(&a[0], &b[0]) | same(&a[1], &b[1]) << 32).trailing_ones()
}

/// Turns the sorted suffixes in `iv` into the tree.
#[inline(always)]
fn tree(s: &[u8], iv: &mut [u32], lv: &mut [u32], min: u32) {
    let n = iv.len();
    let mut open = [0u32; MAX_LEN as usize + 2];
    let mut top = 0;
    let mut before = iv[0] as usize;
    let mut text = front(s, before);
    iv[0] = 0;
    let mut count = 1;
    for r in 1..n {
        if let Some(&q) = iv.get(r + 2 * AHEAD) {
            let q = q as usize;
            prefetch(s, q);
            prefetch(s, q + 63);
            prefetch(lv, q);
        }
        let p = iv[r] as usize;
        let now = front(s, p);
        let len = shared(&text, &now)
            .min(MAX_LEN)
            .min((n - p.max(before)) as u32);
        text = now;
        // Matches too short to use would only make the tree taller.
        let len = if len < min { 0 } else { len << POS_BITS };
        if len > open[top] & !POS {
            top += 1;
            open[top] = len | count;
            count += 1;
        }
        lv[before] = open[top];
        // Close the intervals that this suffix is not in.
        while len < open[top] & !POS {
            let closed = (open[top] & POS) as usize;
            top -= 1;
            if len > open[top] & !POS {
                top += 1;
                open[top] = len | count;
                count += 1;
            }
            iv[closed] = open[top];
        }
        before = p;
    }
    lv[before] = open[top];
    while top > 0 {
        iv[(open[top] & POS) as usize] = open[top - 1];
        top -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    /// Every match by trying all of them: for each length, the nearest.
    fn slow(s: &[u8], i: usize, min: usize) -> Vec<(u32, u32)> {
        let mut found: Vec<(u32, u32)> = Vec::new();
        let mut best = min - 1;
        // Position 0 stands for "none" in the tree.
        for p in (1..i).rev() {
            let n = (0..s.len() - i)
                .take(MAX_LEN as usize)
                .take_while(|&k| s[p + k] == s[i + k])
                .count();
            if n > best {
                found.push((n as u32, (i - p) as u32));
                best = n;
            }
        }
        found.reverse();
        found
    }

    #[test]
    fn finds_the_nearest_match_of_every_length() {
        let mut r = Rng::new(3);
        let mut f = Finder::default();
        for case in 0..60 {
            let n = 2 + r.below(700) as usize;
            let alpha = 1 + r.below(if case % 2 == 0 { 3 } else { 30 });
            let mut s: Vec<u8> = (0..n).map(|_| r.below(alpha) as u8).collect();
            let k = r.below(n as u32 / 2) as usize;
            s.copy_within(..k, n - k);
            f.start(&s, 0, 3, 1 << POS_BITS);
            let mut out = [Match::default(); MAX_LEN as usize + 1];
            for i in 0..n {
                // SAFETY: one visit a position, and room for every length.
                let k = unsafe { f.visit(&mut out) };
                let got: Vec<_> = out[..k].iter().map(|m| (m.len(), m.off())).collect();
                let all = slow(&s, i, 3);
                assert_eq!(got, all, "case {case} position {i}");
            }
        }
    }

    /// With a window, matches must be right, and the nearest of each length is
    /// found at least as far back as half the window.
    #[test]
    fn finds_matches_in_a_moving_window() {
        let mut r = Rng::new(4);
        let mut f = Finder::default();
        for case in 0..60 {
            let n = 2 + r.below(900) as usize;
            let alpha = 1 + r.below(if case % 2 == 0 { 3 } else { 30 });
            let mut s: Vec<u8> = (0..n).map(|_| r.below(alpha) as u8).collect();
            let k = r.below(n as u32 / 2) as usize;
            s.copy_within(..k, n - k);
            let window = 2 * (1 + r.below(150) as usize);
            f.start(&s, 0, 3, window);
            let mut out = [Match::default(); MAX_LEN as usize + 1];
            for i in 0..n {
                // SAFETY: one visit a position, and room for every length.
                let k = unsafe { f.matches(&s, &mut out, 3) };
                let got: Vec<_> = out[..k].iter().map(|m| (m.len(), m.off())).collect();
                assert!(got.is_sorted_by(|a, b| a.0 > b.0 && a.1 > b.1));
                for &(len, off) in &got {
                    let (a, b) = (&s[i - off as usize..], &s[i..]);
                    let same = a.iter().zip(b).take_while(|(a, b)| a == b).count();
                    assert_eq!(len, (same as u32).min(MAX_LEN), "case {case} position {i}");
                }
                for want in slow(&s, i, 3) {
                    // The first position of a window finds and gives nothing.
                    if (want.1 as usize) < window / 2 {
                        assert!(got.contains(&want), "case {case} position {i}");
                    }
                }
            }
        }
    }
}
