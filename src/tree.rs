//! Finds matches of every length for blocks that follow each other.
//!
//! Positions with the same hash of three bytes are in a binary tree, the newest at
//! the root, those with smaller text to its left. Looking for a position's matches
//! takes it apart along the way down, and what remains goes below the
//! position: it becomes the root. This needs no sorting, so it costs the same
//! however short the blocks are.

use crate::parse::Bytes;
use crate::suffix::{MAX_LEN, Match};

const LOG: u32 = 16;
const LEN: usize = MAX_LEN as usize;

#[derive(Default)]
pub(crate) struct Tree {
    /// The newest position for each hash, or 0.
    heads: Vec<u32>,
    /// For each position the roots of what is smaller and larger, or 0.
    kids: Vec<[u32; 2]>,
    /// The first position that is not in a tree yet.
    next: usize,
    /// How many positions are compared at most.
    depth: usize,
}

impl Tree {
    /// Starts over for a text of up to `most` bytes.
    pub(crate) fn start(&mut self, most: usize, depth: usize) {
        self.heads.clear();
        self.heads.resize(1 << LOG, 0);
        self.kids.clear();
        self.kids.reserve_exact(most);
        (self.next, self.depth) = (1, depth);
    }

    /// What was at `by` in the text before is at its start now.
    pub(crate) fn slide(&mut self, by: usize) {
        let len = self.kids.len();
        self.kids.copy_within(by.min(len).., 0);
        self.kids.truncate(len.saturating_sub(by));
        for p in self.heads.iter_mut().chain(self.kids.as_flattened_mut()) {
            *p = p.saturating_sub(by as u32);
        }
        self.next = self.next.saturating_sub(by).max(1);
    }

    /// Adds the positions before `to` that have [`MAX_LEN`] bytes.
    pub(crate) fn catch_up(&mut self, s: &[u8], to: usize) {
        while self.next < to.min((s.len() + 1).saturating_sub(LEN)) {
            self.visit::<false>(s, self.next, &mut []);
        }
    }

    /// Finds the matches for `i`, longest first, puts them in `out` if they are
    /// `WANTED`, and returns how many there are. The position joins its tree if it
    /// is the next one and has [`MAX_LEN`] bytes: otherwise what follows is not
    /// known yet.
    #[inline(always)]
    pub(crate) fn visit<const WANTED: bool>(
        &mut self,
        s: &[u8],
        i: usize,
        out: &mut [Match],
    ) -> usize {
        let left = s.len() - i;
        if left < 4 {
            return 0;
        }
        let add = left >= LEN && i == self.next;
        let most = left.min(LEN);
        let text = Bytes(s);
        // SAFETY: there are four bytes.
        let v = unsafe { text.u32(i) } << 8;
        let h = (v.wrapping_mul(0x9E37_79B1) >> (32 - LOG)) as usize;
        let mut c = self.heads[h] as usize;
        if self.kids.len() <= i {
            self.kids.resize(i + 1, [0; 2]);
        }
        if add {
            self.heads[h] = i as u32;
            self.next = i + 1;
        }
        let kids = &mut self.kids[..i + 1];
        // Where the next smaller and the next larger position goes, and how long
        // they are the same at least.
        let mut open = [(i, 0), (i, 1)];
        let mut same = [0; 2];
        let (mut best, mut n) = (2, 0);
        let mut depth = self.depth;
        // No position comes before its root. This only makes sure of it.
        while c > 0 && c < i && depth > 0 {
            depth -= 1;
            let skip = same[0].min(same[1]);
            let l = text.common_up_to(c, i, skip, most);
            if l > best {
                best = l;
                if WANTED {
                    out[n] = Match::new(l as u32, (i - c) as u32);
                }
                n += 1;
            }
            if l == most {
                if add {
                    // They are the same: this one takes its place.
                    for (k, (p, side)) in open.into_iter().enumerate() {
                        kids[p][side] = kids[c][k];
                    }
                    return finish::<WANTED>(out, n);
                }
                break;
            }
            let side = (s[c + l] > s[i + l]) as usize;
            if add {
                let (p, k) = open[side];
                kids[p][k] = c as u32;
            }
            same[side] = l;
            open[side] = (c, 1 - side);
            c = kids[c][1 - side] as usize;
        }
        if add {
            for (p, side) in open {
                kids[p][side] = 0;
            }
        }
        finish::<WANTED>(out, n)
    }
}

#[inline(always)]
fn finish<const WANTED: bool>(out: &mut [Match], n: usize) -> usize {
    if WANTED {
        out[..n].reverse();
    }
    n
}
