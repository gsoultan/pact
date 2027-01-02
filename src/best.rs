//! Level 10: level 9's coder or the one that sorts, whichever is smaller for
//! each part of the text.
//!
//! Sorting is better for prose and markup, by up to a quarter, and the other
//! for programs, tables and text that says the same things again. Both take
//! long, so most of the text should go through one only. Samples tell which:
//! level 5 and the sort each code an eighth of it, and where level 5 is much
//! larger, the sort is sure to win. The parts that leaves for both become
//! blocks of their own, so a block ends about where the kind of data changes.

use crate::{
    AFTER_DICT, BLOCK_BWT, BLOCK_MIX, Engine, bwt, cm, deepenc, dict, encode_deep,
    encode_deep_after, lz::SMALLER, lzenc, mix, put_block, put_raw,
};

pub(crate) struct Best {
    pub(crate) deep: deepenc::Encoder,
    pub(crate) short: lzenc::Encoder,
    pub(crate) sort: cm::Encoder,
    /// For blocks that are short enough for the dictionary.
    mix: mix::Encoder,
    /// Level 5's coder, for samples.
    quick: lzenc::Encoder,
    /// Places in the text by a hash of what is there, to find [`repeats`].
    places: Vec<u32>,
}

/// The unit in which the text is divided, and how much of each is a sample.
const UNIT: usize = (1 << 20) >> SMALLER;
const SAMPLE: usize = UNIT / 8;
/// How many units there can be.
const UNITS: usize = (1 << crate::MAX_BLOCK_LOG) / UNIT;
/// How large level 5 makes a sample against the sort, if either may be better
/// for the rest. What it is above that counts for the sort, but no more than
/// up to the second number, as samples can be odd.
const EVEN: f32 = 1.2;
const MOST: f32 = 1.3;
/// What a change from one kind to the other has to gain, in the same terms.
const CHANGE: f32 = 0.2;
/// The sort takes many times as long to undo, so it has to save one byte in so
/// many.
const DEAR: usize = 64;
/// How much more the LZ engine may take for level 9's coder to have a chance.
const NEAR: usize = 8;
/// The sort's blocks: just short of 16 MiB, the most it can index, and as
/// aligned as the filter of a later block needs them.
const SORTED: usize = bwt::MAX_BLOCK & !0xFFF;

impl Best {
    pub(crate) fn new() -> Self {
        Best {
            deep: deepenc::Encoder::new().smallest(),
            short: lzenc::Encoder::new(crate::DEEP_LEVEL - 1),
            sort: cm::Encoder::new(),
            mix: mix::Encoder::new(),
            quick: lzenc::Encoder::new(5),
            places: Vec::new(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.deep = self.deep.plain();
        self.short = self.short.plain();
        self.quick = self.quick.plain();
        self.mix = self.mix.plain();
        self
    }

    /// Appends the coded form of `raw` and returns its block type, or None,
    /// leaving `dst` as it was, if that would take `max` bytes or more.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, raw: &[u8], mut max: usize) -> Option<u8> {
        let at = dst.len();
        let sorted = self.sort.encode(dst, raw, max);
        let n = dst.len() - at;
        if sorted {
            max = max.min(n + n / DEAR);
            self.sort.keep(&dst[at..]);
            dst.truncate(at);
        }
        let typ = encode_deep(&mut self.deep, &mut self.short, dst, raw, max);
        if sorted && typ.is_none() {
            dst.extend_from_slice(self.sort.kept(n));
            return Some(BLOCK_BWT);
        }
        typ
    }

    /// The same for a short block, which comes after the dictionary in `text`.
    pub(crate) fn encode_after(
        &mut self,
        dst: &mut Vec<u8>,
        text: &mut [u8],
        max: usize,
    ) -> Option<u8> {
        let at = dst.len();
        let mut best = None;
        let mut n = max;
        // Measurements and pictures have little in common with the dictionary,
        // or with the bytes just before.
        if self.sort.encode(dst, &text[dict::LEN..], max) {
            n = dst.len() - at;
            self.sort.keep(&dst[at..]);
            dst.truncate(at);
            best = Some(BLOCK_BWT);
        }
        if self.mix.encode(dst, text, n - n / DEAR) {
            n = dst.len() - at;
            self.sort.keep(&dst[at..]);
            dst.truncate(at);
            best = Some(BLOCK_MIX | AFTER_DICT);
        }
        let best = best?;
        // What repeats itself takes the others hardly more, and they are undone
        // ten or a hundred times as fast. But that is rare, so first comes one that
        // tells soon if they have a chance.
        let near = (n + n / NEAR).min(max);
        let max = (n + n / DEAR + 1).min(max);
        let other = encode_deep_after(&mut self.deep, &mut self.short, dst, text, near, max);
        if other.is_some() {
            return other;
        }
        dst.extend_from_slice(self.sort.kept(n));
        Some(best)
    }

    /// Divides `raw` and returns how many parts it has, which follow each other
    /// in `parts`: the length, and if the sort is sure to be better. What is at
    /// the end of `dst` while this runs is gone after it.
    fn divide(
        &mut self,
        raw: &[u8],
        dst: &mut Vec<u8>,
        parts: &mut [(usize, bool); UNITS],
    ) -> usize {
        if raw.len() < 2 * UNIT {
            parts[0] = (raw.len(), false);
            return 1;
        }
        let at = dst.len();
        // The best way to get to each unit with the sort and without, and if
        // that way was of the other kind before.
        let (mut sort, mut both) = (0f32, 0f32);
        let mut changed = [(false, false); UNITS];
        let units = raw.chunks(UNIT);
        let n = units.len();
        for (unit, changed) in units.zip(&mut changed) {
            let sample = &unit[..unit.len().min(SAMPLE)];
            let size = |dst: &mut Vec<u8>, ok| {
                let n = if ok { dst.len() - at } else { sample.len() };
                dst.truncate(at);
                n as f32
            };
            let ok = self.quick.encode(dst, sample, 0, sample.len());
            let lz = size(dst, ok);
            let ok = self.sort.encode(dst, sample, sample.len());
            let sorted = size(dst, ok);
            let share = unit.len() as f32 / UNIT as f32;
            let gain = ((lz / sorted).min(MOST) - EVEN) * share;
            *changed = (both - CHANGE > sort, sort - CHANGE > both);
            (sort, both) = (sort.max(both - CHANGE) + gain, both.max(sort - CHANGE));
        }
        // From the last unit to the first. The parts come out the same way.
        let mut kind = sort > both;
        let mut k = 0;
        parts[0] = (0, kind);
        for (i, changed) in changed[..n].iter().enumerate().rev() {
            parts[k].0 += UNIT.min(raw.len() - i * UNIT);
            if i > 0 && (if kind { changed.0 } else { changed.1 }) {
                kind = !kind;
                k += 1;
                parts[k] = (0, kind);
            }
        }
        parts[..=k].reverse();
        k + 1
    }
}

/// If the sort's blocks of `raw` would miss much that is the same in another
/// one. `places` is for this to use.
fn repeats(raw: &[u8], places: &mut Vec<u32>) -> bool {
    /// One in so many places is looked for again, by this many bytes.
    const EVERY: usize = 1 << 10;
    const LEN: usize = 32;
    const LOG: u32 = 17;
    if raw.len() <= SORTED {
        return false;
    }
    places.clear();
    places.resize(1 << LOG, 0);
    let mut found = 0;
    for (i, w) in raw.windows(LEN).enumerate() {
        let (a, b) = (&w[..8], &w[LEN - 8..]);
        let [a, b] = [a, b].map(|x| u64::from_le_bytes(x.try_into().unwrap()));
        let h = (a ^ b.rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - LOG);
        let p = places[h as usize] as usize;
        if p > 0 && i - (p - 1) >= SORTED && raw[p - 1..][..LEN] == *w {
            found += 1;
            // Once for each.
            places[h as usize] = 0;
        } else if i % EVERY == 0 {
            places[h as usize] = i as u32 + 1;
        }
    }
    found > raw.len() / EVERY / 16
}

/// Appends the blocks for `raw` to `dst`; see `write_blocks`.
pub(crate) fn write(
    e: &mut Engine,
    raw: &[u8],
    dst: &mut Vec<u8>,
    check: bool,
    expected: impl Fn(usize) -> usize,
) {
    let mut parts = [(0, false); UNITS];
    let n = e.best().divide(raw, dst, &mut parts);
    let mut next = 0;
    for &(len, sorted) in &parts[..n] {
        let from = next;
        next += len;
        let part = &raw[from..next];
        let sorted = sorted && !repeats(part, &mut e.best().places);
        let expect = |at| expected(from + at);
        if !sorted
            && put_block(dst, part, check, expect(0), |dst| {
                e.encode_filtered(dst, part)
            })
        {
            // The sort is no match for that.
            continue;
        }
        if part.len() <= dict::MOST {
            if !put_block(dst, part, check, expect(0), |dst| e.encode_after(dst, part)) {
                put_raw(dst, part, check, expect(0));
            }
            continue;
        }
        let best = e.best();
        if !sorted && part.len() <= SORTED {
            let code = |dst: &mut Vec<u8>| best.encode(dst, part, part.len());
            if !put_block(dst, part, check, expect(0), code) {
                put_raw(dst, part, check, expect(0));
            }
            continue;
        }
        let at = dst.len();
        for (i, raw) in part.chunks(SORTED).enumerate() {
            let code =
                |dst: &mut Vec<u8>| best.sort.encode(dst, raw, raw.len()).then_some(BLOCK_BWT);
            if !put_block(dst, raw, check, expect(i * SORTED), code) {
                put_raw(dst, raw, check, expect(i * SORTED));
            }
        }
        if sorted {
            continue;
        }
        let n = dst.len() - at;
        let max = part.len().min(n + n / DEAR);
        best.sort.keep(&dst[at..]);
        dst.truncate(at);
        let code = |dst: &mut Vec<u8>| encode_deep(&mut best.deep, &mut best.short, dst, part, max);
        if !put_block(dst, part, check, expect(0), code) {
            dst.extend_from_slice(best.sort.kept(n));
        }
    }
}
