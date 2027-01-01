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

use crate::bwt::{DEPTH, Sorter, ask, prefetch};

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

/// The tree, kept between blocks for its memory.
#[derive(Default)]
pub(crate) struct Finder {
    sorter: Sorter,
    /// An interval's parent and the parent's length, or once visited, the
    /// last position that came by.
    intervals: Vec<u32>,
    /// A position's smallest interval, or once visited, the interval that
    /// this position was last seen in.
    leaves: Vec<u32>,
    /// Positions that have the same [`MAX_LEN`] bytes as one before them, and
    /// how far back the last of those is. Each goes to the slot with the lowest
    /// bits of its number, where a later one may take its place. Empty slots
    /// have 0 for both.
    alike: Vec<[u32; 2]>,
    next: usize,
    /// How many positions there are.
    end: usize,
    /// How far ahead visits have been followed, by position.
    hints: [u32; RING],
}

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
    /// Prepares for the positions of `s`, from 0. Matches shorter than `min`
    /// are left out.
    pub(crate) fn start(&mut self, s: &[u8], min: u32) {
        let n = s.len();
        assert!(n <= 1 << POS_BITS);
        self.next = 0;
        self.end = n;
        self.hints = [0; RING];
        if self.intervals.len() < n {
            self.intervals.resize(n, 0);
            self.leaves.resize(n, 0);
        }
        self.alike.clear();
        self.alike
            .resize((n / 8).next_power_of_two().min(ALIKE), [0; 2]);
        let sa = &mut self.intervals[..n];
        self.sorter.run(s, sa, &mut self.leaves);
        tree(s, sa, &mut self.leaves[..n], min);
    }

    /// Notes the matches `found` at the position last visited, for
    /// [`older`](Self::older).
    #[inline(always)]
    pub(crate) fn note(&mut self, found: &[Match]) {
        if let Some(m) = found.first()
            && m.len() == MAX_LEN
        {
            let at = self.next - 1;
            let slot = at & (self.alike.len() - 1);
            self.alike[slot] = [at as u32, m.off()];
        }
    }

    /// How far before `at`, which was visited, the last position with the same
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
    /// `start` must have been given at least `next + 1` bytes, and `out` have
    /// room for a match of each length up to [`MAX_LEN`].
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
            f.start(&s, 3);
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
}
