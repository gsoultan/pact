//! Text that every block may refer to, for blocks too short to have much of
//! their own to refer to.
//!
//! It stands in front of a block as if the block had started with it. So offsets
//! lead into it from the first byte on, and nothing else about a coder
//! changes: it starts at position [`LEN`] of a buffer that begins with the
//! dictionary.

use crate::bwt::Sorter;
use crate::deepdec;
use crate::parse::{Bytes, ROOM};
use std::sync::OnceLock;

/// How long the dictionary is.
pub(crate) const LEN: usize = 1 << 15;
/// The longest block that may refer to it. Longer ones have no use for it.
pub(crate) const MOST: usize = 1 << 16;

/// The dictionary as a block of level 9.
static CODED: &[u8] = include_bytes!("dict.bin");

pub(crate) fn text() -> &'static [u8] {
    static TEXT: OnceLock<Vec<u8>> = OnceLock::new();
    TEXT.get_or_init(|| {
        let mut text = vec![0; LEN];
        deepdec::Decoder::new()
            .decode(&mut text, CODED)
            .expect("what this was built with");
        text
    })
}

/// The dictionary and a block after it. Takes no memory until it is used.
#[derive(Default)]
pub(crate) struct Window(Vec<u8>);

impl Window {
    fn text(&mut self) -> &mut Vec<u8> {
        if self.0.is_empty() {
            self.0.reserve_exact(LEN + MOST + ROOM);
            self.0.extend_from_slice(text());
        }
        self.0.truncate(LEN);
        &mut self.0
    }

    /// The dictionary with `block` behind it, which has at most [`MOST`] bytes, and
    /// [`ROOM`] more behind that.
    pub(crate) fn with(&mut self, block: &[u8]) -> &mut [u8] {
        debug_assert!(block.len() <= MOST);
        let text = self.text();
        text.extend_from_slice(block);
        text.extend_from_slice(&[0; ROOM]);
        text
    }

    /// The dictionary with room for `len` bytes behind it, at most [`MOST`].
    pub(crate) fn room(&mut self, len: usize) -> &mut [u8] {
        debug_assert!(len <= MOST);
        if self.0.len() < LEN {
            self.text();
        }
        // What was behind it before is overwritten or refused.
        self.0.resize(LEN + len, 0);
        &mut self.0
    }
}

/// A table that a parser fills from the dictionary, once for all threads, and
/// copies for every block.
pub(crate) struct Table<T: 'static>(OnceLock<Vec<T>>);

impl<T: Copy> Table<T> {
    pub(crate) const fn new() -> Self {
        Table(OnceLock::new())
    }

    /// The table, filled by `fill` if this is the first time. That is given the
    /// dictionary.
    pub(crate) fn get(&self, fill: impl FnOnce(&'static [u8]) -> Vec<T>) -> &[T] {
        self.0.get_or_init(|| fill(text()))
    }
}

/// The dictionary's positions in the order of what is there, to look things up.
pub(crate) struct Index {
    order: Vec<u16>,
    /// Where in that the positions with each two first bytes begin.
    begins: Vec<u16>,
}

impl Index {
    /// The only one there is.
    pub(crate) fn get() -> &'static Index {
        static INDEX: OnceLock<Index> = OnceLock::new();
        INDEX.get_or_init(|| {
            let text = text();
            let mut order = vec![0; LEN];
            Sorter::default().run(text, &mut order, &mut vec![0; LEN]);
            // The last byte has none after it.
            order.retain(|&p| p as usize + 2 <= LEN);
            let mut begins = vec![0; (1 << 16) + 1];
            for &p in &order {
                begins[two(text, p as usize) + 1] += 1;
            }
            for i in 1..begins.len() {
                begins[i] += begins[i - 1];
            }
            let order = order.iter().map(|&p| p as u16).collect();
            Index { order, begins }
        })
    }

    /// The longest match for what is at `at` in `s`, which starts with the
    /// dictionary, if that has one of `least` bytes: how long it is, up to
    /// `most`, and how far back.
    #[inline(always)]
    pub(crate) fn find(
        &self,
        s: &[u8],
        at: usize,
        least: usize,
        most: usize,
    ) -> Option<[usize; 2]> {
        debug_assert!(least >= 2 && at >= LEN);
        if at + least > s.len() {
            return None;
        }
        let of = two(s, at);
        let (from, to) = (self.begins[of] as usize, self.begins[of + 1] as usize);
        let same = &self.order[from..to];
        let here = Rest::new(s, at);
        // The best ones are on either side of where this would be.
        let next = same.partition_point(|&p| Rest::new(&s[..LEN], p as usize).less(&here));
        let text = Bytes(s);
        let mut best = None;
        let mut len = least - 1;
        for &p in &same[next.saturating_sub(1)..same.len().min(next + 1)] {
            let n = text.common(p as usize, at).min(most);
            if n > len {
                len = n;
                best = Some([n, at - p as usize]);
            }
        }
        best
    }
}

/// The two bytes at `p`, as a number in the order of texts.
#[inline(always)]
fn two(s: &[u8], p: usize) -> usize {
    (s[p] as usize) << 8 | s[p + 1] as usize
}

/// What is at a place, after its first two bytes.
struct Rest<'a>(&'a [u8]);

impl<'a> Rest<'a> {
    #[inline(always)]
    fn new(s: &'a [u8], p: usize) -> Self {
        Rest(&s[p + 2..])
    }

    #[inline(always)]
    fn less(&self, other: &Self) -> bool {
        match (self.0.first_chunk(), other.0.first_chunk()) {
            (Some(a), Some(b)) if a != b => u64::from_be_bytes(*a) < u64::from_be_bytes(*b),
            _ => self.0 < other.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    /// The index finds the longest match, however it looks.
    #[test]
    fn finds_the_longest() {
        let mut r = Rng::new(5);
        let mut s = text().to_vec();
        for _ in 0..200 {
            let m = 1 + r.below(30) as usize;
            let at = r.below((LEN - m) as u32) as usize;
            s.extend_from_within(at..at + m);
            s.push(r.next() as u8);
        }
        s.extend_from_slice(&text()[..100]);
        s.extend_from_slice(&text()[LEN - 100..]);
        // What goes on after the dictionary's end does not have to be found.
        let same = |p: usize, at: usize| {
            let both = s[p..LEN].iter().zip(&s[at..]);
            both.take_while(|(a, b)| a == b).count()
        };
        for at in LEN..s.len() {
            let longest = (0..LEN - 1).map(|p| same(p, at)).max().unwrap();
            for (least, most) in [(2, 1000), (5, 1000), (3, 12)] {
                let found = Index::get().find(&s, at, least, most);
                let n = found.map_or(0, |f| f[0]);
                assert!(
                    n >= longest.min(most) || longest < least,
                    "{at} {n} {longest}"
                );
                if let Some([n, off]) = found {
                    assert!((least..=most).contains(&n) && off > at - LEN && off <= at);
                    assert!(s[at - off..][..n] == s[at..][..n]);
                }
            }
        }
    }
}
