//! Predicts how addresses change between two versions of a program.
//!
//! When something grows, all that follows moves, and so every address of it in the
//! program changes, by as much as others near it. This walks over the parts that
//! a new version has from the old one, and wherever the old bytes look like an address,
//! it says what they should be now. The encoder writes down only where that is wrong. Both
//! sides learn from what the right bytes were, in the same way, so the decoder makes the
//! same predictions.
//!
//! There are two kinds of address. In x86 code they are relative to the instruction's
//! end, so those change too when only the distance does. In tables they are whole
//! numbers of 4 bytes at a multiple of 4.

use crate::versions::Copied;

/// What the walk does with the bytes it comes to, in order.
pub(crate) trait Side {
    /// The old bytes `from..from + n` are what should be at `at`.
    fn copy(&mut self, at: usize, from: usize, n: usize);
    /// Four bytes should be this. Returns what they are.
    fn field(&mut self, at: usize, guess: u32) -> u32;
    /// Four bytes that the walk has been over.
    fn right(&self, at: usize) -> u32;
}

/// How far something moved, by a key that its address has.
type Slot = (u32, u32);

const EXACT_LOG: u32 = 18;
const NEAR_LOG: u32 = 14;
/// Addresses in code, and in tables, that are equal but for so many low bits move
/// together.
const NEAR: u32 = 10;
const NEAR_WORD: u32 = 14;
/// How sure a prediction can get, and that addresses are in tables here.
const SUREST: i16 = 60;
const MOST_CREDIT: i32 = 40;
/// Words that are further from 0 are no addresses or distances, and neither are some that
/// are nearer.
const WORDS: std::ops::Range<u32> = 256..1 << 28;
/// The kinds of instruction with an address: see [`kind`].
const KINDS: usize = 1 << 12;

pub(crate) struct Moved {
    exact: Vec<Slot>,
    near: Vec<Slot>,
    words: Vec<Slot>,
    /// How well the first two did after each kind of instruction.
    sure: Vec<[i16; 2]>,
    /// How well the third did, by which of the last eight words had changed.
    sure_word: [i16; 256],
    fast_x86: bool,
}

#[inline(always)]
fn hash(key: u32, log: u32) -> usize {
    (key.wrapping_mul(0x9E37_79B1) >> (32 - log)) as usize
}

/// A number for the instruction whose last bytes before an address are `a` and `b`, or
/// None if that is none: a call, a jump, one with a condition, or one with an operand
/// relative to the next instruction.
#[inline(always)]
fn kind(a: u8, b: u8) -> Option<usize> {
    if b & 0xC7 == 5 {
        Some(1 << 11 | (b as usize & 0x38) << 5 | a as usize)
    } else if b & 0xFE == 0xE8 || (a == 0x0F && b & 0xF0 == 0x80) {
        Some(b as usize)
    } else {
        None
    }
}

/// A word that was not predicted, or has just been.
#[derive(Clone, Copy)]
struct Word {
    at: usize,
    was: u32,
    /// How far it should have moved, or 0 if there is no telling.
    by: u32,
    /// Whether that has been right often enough.
    sure: bool,
}

impl Moved {
    pub(crate) fn new() -> Self {
        Moved {
            exact: vec![(0, 0); 1 << EXACT_LOG],
            near: vec![(0, 0); 1 << NEAR_LOG],
            words: vec![(0, 0); 1 << NEAR_LOG],
            sure: vec![[0; 2]; KINDS],
            sure_word: [0; 256],
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    fn reset(&mut self) {
        self.exact.fill((0, 0));
        self.near.fill((0, 0));
        self.words.fill((0, 0));
        self.sure.fill([0; 2]);
        self.sure_word.fill(0);
    }

    /// Learns what became of a word.
    #[inline(always)]
    fn note(&mut self, w: Word, is: u32, changed: &mut u8, credit: &mut i32) {
        let by = is.wrapping_sub(w.was);
        if w.by != 0 {
            let right = by == w.by;
            let step = if right { 3 } else { -1 - 3 * (by == 0) as i32 };
            let s = &mut self.sure_word[*changed as usize];
            *s = (*s + step as i16).clamp(-SUREST, SUREST);
        }
        if w.sure {
            let right = by == w.by;
            let step = if right { 2 } else { -1 - 2 * (by == 0) as i32 };
            *credit = (*credit + step).clamp(-MOST_CREDIT, MOST_CREDIT);
        }
        let key = w.was >> NEAR_WORD;
        // An address does not move further than this.
        if (by as i32).unsigned_abs() < 1 << 24 {
            self.words[hash(key, NEAR_LOG)] = (key, by);
            *changed = *changed << 1 | (by != 0) as u8;
        } else {
            *changed <<= 1;
        }
    }

    /// Walks over `copies`.
    pub(crate) fn walk(&mut self, old: &[u8], copies: &[Copied], side: &mut impl Side) {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.walk_x86(old, copies, side) },
            _ => self.walk_any(old, copies, side),
        }
    }

    /// [`walk_any`](Self::walk_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn walk_x86(&mut self, old: &[u8], copies: &[Copied], side: &mut impl Side) {
        self.walk_any(old, copies, side);
    }

    #[inline(always)]
    fn walk_any(&mut self, old: &[u8], copies: &[Copied], side: &mut impl Side) {
        self.reset();
        let (mut changed, mut credit) = (0u8, 0i32);
        let most = (old.len() + old.len() / 4) as u32;
        for c in copies {
            let was = &old[c.old..c.old + c.len];
            // The distance changes with the place.
            let shift = (c.new as u32).wrapping_sub(c.old as u32);
            let (mut j, mut from) = (0, 0);
            let mut open: Option<Word> = None;
            while j + 4 <= c.len {
                let four = u32::from_le_bytes(*was[j..].first_chunk().unwrap());
                if (c.old + j) % 4 == 0 {
                    if let Some(w) = open.take() {
                        if from < j {
                            side.copy(c.new + from, c.old + from, j - from);
                            from = j;
                        }
                        let is = side.right(w.at);
                        self.note(w, is, &mut changed, &mut credit);
                    }
                    if WORDS.contains(&(four as i32).unsigned_abs()) {
                        let key = four >> NEAR_WORD;
                        let slot = self.words[hash(key, NEAR_LOG)];
                        let by = if slot.0 == key { slot.1 } else { 0 };
                        let w = Word {
                            at: c.new + j,
                            was: four,
                            by,
                            sure: by != 0 && self.sure_word[changed as usize] > 3,
                        };
                        if credit > 0 && w.sure {
                            side.copy(c.new + from, c.old + from, j - from);
                            let is = side.field(w.at, four.wrapping_add(w.by));
                            self.note(w, is, &mut changed, &mut credit);
                            j += 4;
                            from = j;
                            continue;
                        }
                        open = Some(w);
                    } else {
                        changed <<= 1;
                    }
                }
                if j >= 2
                    && let Some(kind) = kind(was[j - 2], was[j - 1])
                {
                    let target = (c.old + j + 4) as u32;
                    let target = target.wrapping_add(four);
                    if four != 0 && target < most {
                        side.copy(c.new + from, c.old + from, j - from);
                        if self.address(c.new + j, four, target, shift, kind, side) {
                            credit = (credit - 2).max(-MOST_CREDIT);
                        }
                        j += 4;
                        from = j;
                        continue;
                    }
                }
                j += 1;
            }
            if from < c.len {
                side.copy(c.new + from, c.old + from, c.len - from);
            }
            if let Some(w) = open {
                let is = side.right(w.at);
                self.note(w, is, &mut changed, &mut credit);
            }
        }
    }

    /// An address in code: `was`, of `target`, by now `shift` further on.
    #[inline(always)]
    fn address(
        &mut self,
        at: usize,
        was: u32,
        target: u32,
        shift: u32,
        kind: usize,
        side: &mut impl Side,
    ) -> bool {
        let near = target >> NEAR;
        let slots = [hash(target, EXACT_LOG), hash(near, NEAR_LOG)];
        let (e, n) = (self.exact[slots[0]], self.near[slots[1]]);
        let by = [(e.0 == target).then_some(e.1), (n.0 == near).then_some(n.1)];
        let sure = &mut self.sure[kind];
        let (mut best, mut guess) = (0, was);
        for (by, sure) in by.iter().zip(&*sure) {
            if let Some(by) = by
                && *sure > best
            {
                (best, guess) = (*sure, was.wrapping_add(*by).wrapping_sub(shift));
            }
        }
        let is = side.field(at, guess);
        for (by, sure) in by.iter().zip(sure) {
            if let Some(by) = by {
                let right = was.wrapping_add(*by).wrapping_sub(shift) == is;
                let step = match (right, is == was) {
                    (true, false) => 4,
                    (true, true) => 1,
                    (false, false) => -3,
                    (false, true) => -8,
                };
                *sure = (*sure + step).clamp(-SUREST, SUREST);
            }
        }
        let moved = is.wrapping_sub(was).wrapping_add(shift);
        if (moved as i32).unsigned_abs() < 1 << 24 {
            self.exact[slots[0]] = (target, moved);
            self.near[slots[1]] = (near, moved);
        }
        is == guess && is != was
    }
}
