//! Finds which parts of a file come from an older version of it.
//!
//! A part is kept as one copy as long as most of its bytes are the same: a new version of
//! a program has many parts where only addresses changed, and those few bytes are
//! cheaper to correct than a new copy is to describe.

use crate::cpu;

/// A part of the new version, `len` bytes from `new` on, that is nearly the same as
/// what the old one has from `old` on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Copied {
    pub(crate) new: usize,
    pub(crate) old: usize,
    pub(crate) len: usize,
}

/// No copy is shorter.
pub(crate) const SHORTEST: usize = 16;
/// How many bytes are looked up at once, and how far apart the places are in the old
/// version that can be found. So nothing escapes that is as long as both together.
const WIDTH: usize = 16;
const APART: usize = 16;
/// The same for text, where short strings come up again in too many places.
const WIDTH_TEXT: usize = 64;
const APART_TEXT: usize = 32;
/// Over how many bytes a short match may make up for it, if most are the same.
const AHEAD: usize = 256;
/// How many bytes have to be the same for a copy to start somewhere else. Text that is
/// shorter is cheaper to write again, unless it is within [`STEP`] bytes of where the last
/// copy goes on.
const LEAST: usize = 32;
const LEAST_TEXT: usize = 384;
const LEAST_STEP: usize = 64;
const STEP: usize = 128;
/// How many more bytes have to be the same there than where the last copy goes on.
const BETTER: usize = 8;
/// A copy ends where this many more bytes were different than the same.
const DROP: usize = 64;
/// How many bytes are looked at to tell whether a copy goes on, and how many of them have
/// to be the same: more than this, and for no other place to be looked up, this.
const SOON: usize = 32;
const SOON_SAME: usize = 24;
const SOON_SURE: usize = 28;
/// Positions in the old version from here on are never found.
const MOST: usize = u32::MAX as usize;
/// How many places there are for what is near, and how far that goes in either direction.
const NEAR_LOG: u32 = 12;
const NEAR_AHEAD: usize = 1 << 10;
const NEAR_BEHIND: usize = 1 << 10;

pub(crate) struct Finder {
    /// Where some bytes are in the old version: the position by [`APART`], plus 1, and
    /// above that, as far as there is room, bits of their hash.
    table: Vec<u32>,
    shift: u32,
    /// What of that is the position.
    places: u32,
    /// The same for what is near to where the last copy goes on, up to `near_to`.
    near: Vec<u32>,
    near_to: usize,
    pub(crate) copies: Vec<Copied>,
    fast_x86: bool,
}

#[inline(always)]
fn word(s: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(*s[i..].first_chunk().unwrap())
}

/// How many bytes `a` and `b` have in common at the start.
#[inline(always)]
fn common(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut i = 0;
    for (x, y) in a.as_chunks::<32>().0.iter().zip(b.as_chunks::<32>().0) {
        if x != y {
            break;
        }
        i += 32;
    }
    while i + 8 <= n {
        let x = word(a, i) ^ word(b, i);
        if x != 0 {
            return i + x.trailing_zeros() as usize / 8;
        }
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

/// How many bytes `a` and `b` have in common at the end, at most `most`.
#[inline(always)]
fn common_end(a: &[u8], b: &[u8], most: usize) -> usize {
    let same = |(x, y): &(&u8, &u8)| x == y;
    (a.iter().rev().zip(b.iter().rev()).take(most))
        .take_while(same)
        .count()
}

/// How many bytes of `a` and `b` are the same.
#[inline(always)]
fn same(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).filter(|(x, y)| x == y).count()
}

/// Whether text can have this byte.
#[inline(always)]
fn is_text(b: u8) -> bool {
    b >= 32 || matches!(b, 9..=13)
}

/// The same for eight bytes: the top bit of those it can not have.
#[inline(always)]
fn not_text(x: u64) -> u64 {
    const ALL: u64 = 0x0101_0101_0101_0101;
    let low = x & (0x7F * ALL);
    // The top bit of each byte that is at least `n`.
    let least = |n: u64| low + (0x80 - n) * ALL;
    !(x | least(32) | least(9) & !least(14)) & (0x80 * ALL)
}

/// How much of `pairs` a copy should take in, from the start: as much as makes the
/// number of bytes that are the same the largest, less those that are not.
#[inline(always)]
fn extent<'a>(pairs: impl Iterator<Item = (&'a u8, &'a u8)>) -> usize {
    let (mut sum, mut best, mut len) = (0, 0, 0);
    for (i, (x, y)) in pairs.enumerate() {
        sum += if x == y { 1 } else { -1 };
        if sum > best {
            (best, len) = (sum, i + 1);
        } else if sum < best - DROP as i64 {
            break;
        }
    }
    len
}

/// The copy being made.
struct Open {
    new: usize,
    old: usize,
    /// Up to here it has been found to go on.
    end: usize,
}

/// Tells where there is text, for places that only go up.
struct Texts<'a> {
    s: &'a [u8],
    /// How far it has looked, and where what it found last that is not text ends.
    to: usize,
    bad: usize,
}

impl<'a> Texts<'a> {
    fn new(s: &'a [u8]) -> Self {
        Texts { s, to: 0, bad: 0 }
    }

    /// Whether there are [`WIDTH_TEXT`] bytes of text at `i`.
    #[inline(always)]
    fn at(&mut self, i: usize) -> bool {
        let end = i + WIDTH_TEXT;
        if end > self.s.len() {
            return false;
        }
        self.to = self.to.max(i);
        while self.to < end {
            if let Some(eight) = self.s[self.to..end].first_chunk() {
                let not = not_text(u64::from_le_bytes(*eight));
                if not != 0 {
                    self.bad = self.to + 8 - not.leading_zeros() as usize / 8;
                }
                self.to += 8;
            } else {
                self.to += 1;
                if !is_text(self.s[self.to - 1]) {
                    self.bad = self.to;
                }
            }
        }
        self.bad <= i
    }
}

impl Finder {
    pub(crate) fn new() -> Self {
        Finder {
            table: Vec::new(),
            shift: 0,
            places: 0,
            near: Vec::new(),
            near_to: 0,
            copies: Vec::new(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    #[inline(always)]
    fn slot(&self, s: &[u8], i: usize, text: bool) -> (usize, u32) {
        const M: u64 = 0x9E37_79B1_85EB_CA87;
        let mut x = word(s, i).wrapping_mul(M) ^ word(s, i + 8).rotate_left(32);
        if text {
            for j in (16..WIDTH_TEXT).step_by(16) {
                let (a, b) = (word(s, i + j), word(s, i + j + 8));
                x = (x.wrapping_mul(M) ^ a).rotate_left(29);
                x = x.wrapping_mul(M) ^ b;
            }
        }
        x ^= x >> 32;
        let x = x.wrapping_mul(M);
        ((x >> self.shift) as usize, x as u32 & !self.places)
    }

    #[inline(always)]
    fn learn(&mut self, old: &[u8]) {
        let old = &old[..old.len().min(MOST)];
        let n = old.len() / APART;
        let log = (n + 1).next_power_of_two().ilog2().clamp(NEAR_LOG, 30);
        self.shift = 64 - log;
        self.places = ((n + 2).next_power_of_two() - 1) as u32;
        self.table.clear();
        self.table.resize(1 << log, 0);
        self.near.clear();
        self.near.resize(1 << NEAR_LOG, 0);
        self.near_to = 0;
        if old.len() < WIDTH {
            return;
        }
        let mut texts = Texts::new(old);
        for i in (0..=old.len() - WIDTH).step_by(APART) {
            let text = texts.at(i);
            if !text || i % APART_TEXT == 0 {
                let (slot, check) = self.slot(old, i, text);
                self.table[slot] = ((i / APART) as u32 + 1) | check;
            }
        }
    }

    /// Takes in what is near to `here` in the old version.
    #[inline(always)]
    fn learn_near<'a>(&mut self, old: &'a [u8], here: usize, texts: &mut Texts<'a>) {
        let to = (here + NEAR_AHEAD).min(old.len().min(MOST).saturating_sub(WIDTH - 1));
        if self.near_to > here + 4 * NEAR_AHEAD {
            self.near_to = 0;
            *texts = Texts::new(old);
        }
        let from = self.near_to.max(here.saturating_sub(NEAR_BEHIND)) / APART * APART;
        if from >= to {
            return;
        }
        for i in (from..to).step_by(APART) {
            let text = texts.at(i);
            if !text || i % APART_TEXT == 0 {
                let (slot, check) = self.slot(old, i, text);
                let slot = slot >> (64 - self.shift - NEAR_LOG);
                self.near[slot] = ((i / APART) as u32 + 1) | check;
            }
        }
        self.near_to = to.next_multiple_of(APART);
    }

    /// Ends the copy `o`, where the next one starts from `old[at..]` at `new[i..]`. Returns
    /// how far before that it starts.
    #[inline(always)]
    fn close(&mut self, old: &[u8], new: &[u8], o: &Open, i: usize, at: usize) -> usize {
        let end = o.old + (o.end - o.new);
        let more = extent(new[o.end..i].iter().zip(&old[end..]));
        let room = i - o.end;
        let back = (new[o.end..i].iter().rev()).zip(old[..at].iter().rev());
        let mut less = extent(back);
        let mut more = more;
        if more + less > room {
            // Divide what both would take where that gives the most.
            let both = more + less - room;
            let (x, y) = (o.end + more - both, at - less);
            let (mut sum, mut best, mut cut) = (0i64, 0, 0);
            for j in 0..both {
                sum += (new[x + j] == old[end + more - both + j]) as i64;
                sum -= (new[x + j] == old[y + j]) as i64;
                if sum > best {
                    (best, cut) = (sum, j + 1);
                }
            }
            more -= both - cut;
            less -= cut;
        }
        let len = o.end + more - o.new;
        if len >= SHORTEST {
            self.copies.push(Copied {
                new: o.new,
                old: o.old,
                len,
            });
        }
        less
    }

    /// Looks for a better place in the old version for what is at `new[i..]` than `o`, which
    /// would go on at `old[here..]`. Returns where a copy from there starts: how far before
    /// `i`, and in the old version.
    #[inline(always)]
    fn jump(
        &self,
        [old, new]: [&[u8]; 2],
        o: &Open,
        [i, here]: [usize; 2],
        text: bool,
    ) -> Option<[usize; 2]> {
        let (slot, check) = self.slot(new, i, text);
        let near = self.near[slot >> (64 - self.shift - NEAR_LOG)];
        let far = self.table[slot];
        let goes_on = old.get(here..).unwrap_or(&[]);
        let (mut most, mut best) = (0, None);
        for at in [near, if far == near { 0 } else { far }] {
            if at & !self.places != check || at & self.places == 0 {
                continue;
            }
            let at = ((at & self.places) - 1) as usize * APART;
            let ahead = common(&old[at..], &new[i..]);
            if ahead < WIDTH {
                continue;
            }
            let back = common_end(&old[..at], &new[o.end..i], APART);
            let n = ahead + back;
            let least = match text {
                true if at.abs_diff(here) < STEP => LEAST_STEP,
                true => LEAST_TEXT,
                false => LEAST,
            };
            let score = if n >= least {
                let before = old.get(here.wrapping_sub(back)..).unwrap_or(&[]);
                let on = same(&new[i - back..i + ahead], before);
                if n > on + BETTER { AHEAD + n } else { 0 }
            } else if text {
                0
            } else {
                // Most of what follows may be the same all the same. Where the last copy
                // is not so bad, only addresses may have changed, and that is no reason to
                // leave it.
                let new = &new[i..new.len().min(i + AHEAD)];
                let (on, n) = (same(new, goes_on), same(new, &old[at..]));
                if n > AHEAD / 8 * 7 && n > on + on / 4 + 16 {
                    n
                } else {
                    0
                }
            };
            if score > most {
                (most, best) = (score, Some([back, at - back]));
            }
        }
        best
    }

    /// Finds the parts of `new` that come from `old`, in order, and puts them in
    /// `self.copies`.
    pub(crate) fn find(&mut self, old: &[u8], new: &[u8]) {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.find_x86(old, new) },
            _ => self.find_any(old, new),
        }
    }

    /// [`find_any`](Self::find_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2, LZCNT and POPCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    unsafe fn find_x86(&mut self, old: &[u8], new: &[u8]) {
        self.find_any(old, new);
    }

    #[inline(always)]
    fn find_any(&mut self, old: &[u8], new: &[u8]) {
        self.copies.clear();
        self.learn(old);
        let mut o = Open {
            new: 0,
            old: 0,
            end: 0,
        };
        let (mut i, mut alone) = (0, 0usize);
        let (mut texts, mut olds) = (Texts::new(new), Texts::new(old));
        while i + WIDTH <= new.len() {
            // Where the last copy would go on.
            let here = o.old + (i - o.new);
            let (a, b) = (&new[i..], old.get(here..).unwrap_or(&[]));
            let n = common(a, b);
            let soon = if n >= SHORTEST {
                SOON
            } else {
                same(&a[..SOON.min(a.len())], b)
            };
            let goes_on = soon > SOON_SAME;
            if goes_on {
                // What is between may be something else.
                let gap = &new[o.end..i];
                let was = &old[here - gap.len()..here];
                if gap.len() > DROP && 5 * same(gap, was) < 2 * gap.len() {
                    let less = self.close(old, new, &o, i, here);
                    (o.new, o.old) = (i - less, here - less);
                }
                (o.end, alone) = (i, 0);
                if n >= SHORTEST {
                    i += n;
                    o.end = i;
                    continue;
                }
                if soon >= SOON_SURE {
                    i += SHORTEST;
                    continue;
                }
            }
            let text = texts.at(i);
            self.learn_near(old, here, &mut olds);
            if let Some([back, at]) = self.jump([old, new], &o, [i, here], text) {
                let from = i - back;
                let less = self.close(old, new, &o, from, at);
                (o.new, o.old) = (from - less, at - less);
                i += common(&old[at + back..], &new[i..]);
                (o.end, alone) = (i, 0);
                continue;
            }
            i += if goes_on {
                SHORTEST
            } else {
                // Most often this goes on for long, and the table is large.
                if i + SOON + WIDTH_TEXT <= new.len() {
                    let (slot, _) = self.slot(new, i + 16, text);
                    cpu::will_read((&raw const self.table[slot]).cast());
                }
                alone += 1;
                // Odd, so that no places in the old version stay out of step.
                1 + 2 * (alone >> 9).min(3)
            };
        }
        self.close(old, new, &o, new.len(), 0);
    }
}
