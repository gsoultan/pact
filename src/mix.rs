//! Level 10's coder for short blocks. It predicts every byte from eight things at
//! once and learns which of them to trust.
//!
//! Short blocks have little to copy from, so what counts is how well single bytes
//! are foretold. This takes a few hundred instructions for each, in both
//! directions, and makes text about a sixth smaller than matches do. A block
//! always comes after the dictionary (see [`dict`]), from which the model has
//! learnt what to expect.
//!
//! ```text
//! u32     the coder's state
//! u16...  words
//! ```
//!
//! # Contexts
//!
//! A byte is coded as two halves, the high one first. The model has [`ROWS`] rows,
//! and eight of them predict each half. They are found by the order-0 context
//! (none), the last byte, the last 2, 3, 4 and 6 bytes, the letters and digits
//! since the last other byte, and the byte that came after the last place with the
//! same five bytes as here, with whether more than eight match there. Each
//! gives a number, [`Contexts`], whose top bits choose a row and whose next
//! bits are a tag to tell it from others that share the row. For the low half,
//! the high one is mixed into both.
//!
//! A row holds for each of the 16 symbols how much likelier it is than the
//! first, as a logarithm in units of 1/2048. In the place of the first, which
//! would be 0, are the tag and how often the row was used, up to 255. A row with
//! another tag counts as one never used, which has zeros.
//!
//! # Mixing
//!
//! The logarithms are summed up with weights. There is a set of those for each
//! half and for how long the match is: none, below 16, below 32 or longer. What
//! that gives is turned into counts out of 2^15, at least one for each symbol.
//! After the symbol is known, the rows move in its direction, the faster the less
//! they were used, and so do the weights.
//!
//! All of this is done in whole numbers, and [`Plain`] says exactly how.
//!
//! # Coding
//!
//! One state of 32 bits codes all halves (rANS). When it falls below 2^16, the
//! next word comes in at the bottom. At the end it is back at 2^16.

use crate::Error;
use crate::dict;
use std::hint::select_unpredictable;
use std::sync::OnceLock;

/// How many rows predict a half.
const N: usize = 8;
/// What a row holds: see above.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct Row([i16; 16]);

/// The rows of each context, as a power of two.
const LOGS: [u32; N] = [7, 13, 14, 14, 14, 14, 14, 14];
/// Where those of each start, and how many there are.
const STARTS: [u32; N] = starts().0;
const ROWS: usize = starts().1;

const fn starts() -> ([u32; N], usize) {
    let (mut s, mut at, mut i) = ([0; N], 0, 0);
    while i < N {
        s[i] = at;
        at += 1 << LOGS[i];
        i += 1;
    }
    (s, at as usize)
}

/// How far a context is shifted to get its row, and its tag. The first two
/// have a row for every context, and need none.
const ROW_SHIFTS: [u32; N] = {
    let (mut s, mut i) = ([0; N], 0);
    while i < N {
        s[i] = 32 - LOGS[i];
        i += 1;
    }
    s
};
const TAG_SHIFTS: [u32; N] = {
    let (mut s, mut i) = ([0; N], 0);
    while i < N {
        s[i] = if i < 2 { 0 } else { 24 - LOGS[i] };
        i += 1;
    }
    s
};

/// What is mixed into the number of a row for the high half, and for the low one
/// after each high one.
static HALVES: [[u32; N]; 17] = {
    let mut t = [[0; N]; 17];
    let mut k = 0;
    while k < 17 {
        let mut i = 0;
        while i < N {
            t[k][i] = if i < 2 {
                k as u32
            } else {
                (k as u32 * 29) & 127
            };
            i += 1;
        }
        k += 1;
    }
    t
};
/// What is added to tags for each of those.
const TAG_STEP: u32 = 37;

/// Counts are out of `1 << BITS`.
const BITS: u32 = 15;
/// States are at least this between halves.
const LOW: u32 = 1 << 16;

/// `exp(-i)` and `exp(-i / 16)`, out of 65535.
const EXP: [[u16; 16]; 2] = [
    [
        65535, 24109, 8869, 3263, 1200, 442, 162, 60, 22, 8, 3, 1, 0, 0, 0, 0,
    ],
    [
        65535, 61564, 57834, 54330, 51039, 47946, 45042, 42313, 39749, 37341, 35078, 32953, 30957,
        29081, 27319, 25664,
    ],
];

/// How far a row that was used `n` times moves, out of 2^15.
static RATES: [i16; 256] = {
    let (mut r, mut n) = ([0; 256], 0);
    while n < 256 {
        r[n] = (409 + 20480 / (5 + 4 * n)) as i16;
        n += 1;
    }
    r
};
/// What a weight starts at, which stands for 1. Sums are kept in units of 1/512.
const WEIGHT: i16 = 1 << 13;
/// How slowly weights learn, as a power of two.
const SLOW: u32 = 18;

/// A set of weights for each half and each class of matches.
type Weights = [[i16; N]; 8];

/// What the contexts of a byte come to.
type Contexts = [u32; N];

/// Places by the five bytes before them.
const PLACES_LOG: u32 = 16;
/// A match has at least so many bytes, and is not looked at further than this.
const LEAST: usize = 4;
const MOST: usize = 32;

/// All that is learnt.
#[derive(Clone)]
struct Model {
    rows: Box<[Row]>,
    weights: Weights,
    /// Where in the text the last place after each five bytes is, or 0.
    places: Box<[u32]>,
}

/// The model after the dictionary, and what was changed in it since.
struct Changed {
    model: Model,
    /// The numbers of rows and places that were used, unless those were too many.
    rows: Vec<Contexts>,
    places: Vec<u16>,
}

/// For so many bytes the rows that were used are listed, and only those put
/// back. From there on it is about as fast to put back all.
const LISTED: usize = 1 << 13;

fn after_dict() -> &'static Model {
    static MODEL: OnceLock<Model> = OnceLock::new();
    MODEL.get_or_init(|| {
        let mut c = Changed {
            model: Model {
                rows: vec![Row([0; 16]); ROWS].into(),
                weights: [[WEIGHT; N]; 8],
                places: vec![0; 1 << PLACES_LOG].into(),
            },
            rows: Vec::with_capacity(2 * LISTED),
            places: Vec::with_capacity(dict::LEN),
        };
        let mut text = dict::text().to_vec();
        c.code(&mut text, 0, 1, &mut Learn, crate::cpu::fast_x86());
        c.model
    })
}

impl Changed {
    /// A model that goes on from block to block, so nothing is put back.
    fn lasting() -> Self {
        Changed {
            model: after_dict().clone(),
            rows: Vec::new(),
            places: Vec::new(),
        }
    }

    /// Goes back to what the dictionary has taught, but still knows all places.
    fn forget(&mut self) {
        let was = after_dict();
        self.model.weights = was.weights;
        self.model.rows.copy_from_slice(&was.rows);
    }

    /// Goes back to how it is after the dictionary.
    fn start(&mut self) {
        self.forget();
        self.model.places.copy_from_slice(&after_dict().places);
    }

    /// Takes note of the places in `text[from..]`, which is not coded.
    fn note(&mut self, text: &[u8], from: usize) {
        for i in from.max(5)..text.len() {
            let mut v = [0; 8];
            v[..5].copy_from_slice(&text[i - 5..i]);
            self.model.places[slot(u64::from_le_bytes(v))] = i as u32;
        }
    }

    /// What was at `by` in the text before is at its start now.
    fn slide(&mut self, by: usize) {
        for p in &mut self.model.places {
            *p = p.saturating_sub(by as u32);
        }
    }

    fn new() -> Self {
        Changed {
            model: after_dict().clone(),
            rows: Vec::with_capacity(2 * LISTED),
            places: Vec::with_capacity(dict::MOST),
        }
    }

    /// Puts everything back to how it is after the dictionary.
    fn reset(&mut self) {
        let was = after_dict();
        self.model.weights = was.weights;
        if self.rows.len() == self.rows.capacity() {
            self.model.rows.copy_from_slice(&was.rows);
        } else {
            for &r in self.rows.as_flattened() {
                self.model.rows[r as usize] = was.rows[r as usize];
            }
        }
        for &p in &self.places {
            self.model.places[p as usize] = was.places[p as usize];
        }
        self.rows.clear();
        self.places.clear();
    }

    /// Codes `text[from..]`, which the decoder fills in. Matches are only looked for
    /// after places from `least` on.
    fn code(
        &mut self,
        text: &mut [u8],
        from: usize,
        least: usize,
        ans: &mut impl Ans,
        fast_x86: bool,
    ) {
        match fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.code_x86(text, from, least, ans) },
            // SAFETY: this asks nothing of the CPU.
            _ => unsafe { self.code_any::<Plain>(text, from, least, ans) },
        }
    }

    /// [`code_any`](Self::code_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2, LZCNT and POPCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    unsafe fn code_x86(&mut self, text: &mut [u8], from: usize, least: usize, ans: &mut impl Ans) {
        // SAFETY: as the caller promises.
        unsafe { self.code_any::<x86::V3>(text, from, least, ans) }
    }

    /// # Safety
    /// The CPU must have the features of `K`.
    #[inline(always)]
    unsafe fn code_any<K: Kernel>(
        &mut self,
        text: &mut [u8],
        from: usize,
        least: usize,
        ans: &mut impl Ans,
    ) {
        let mut word = 0u32;
        // How long the match here is, and where it goes on.
        let (mut len, mut next) = (0, 0);
        for i in from..text.len() {
            let before = match text[..i].last_chunk::<8>() {
                Some(b) => u64::from_le_bytes(*b),
                None => (text[..i].iter().enumerate())
                    .fold(0, |v, (k, &b)| v | (b as u64) << (8 * (8 - i + k))),
            };
            let last = (before >> 56) as u8;
            word = match last {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | 128.. => {
                    (word.wrapping_add((last | 32) as u32 + 1)).wrapping_mul(0x2F0B_4C47)
                }
                _ => 0,
            };
            if len > 0 && i > from && text[next] == last {
                (len, next) = (len + 1, next + 1);
            } else {
                len = 0;
            }
            if i >= 5 {
                let slot = slot(before >> 24);
                let place = &mut self.model.places[slot];
                let p = std::mem::replace(place, i as u32) as usize;
                if self.places.len() < self.places.capacity() {
                    self.places.push(slot as u16);
                }
                if len == 0 && p >= least {
                    let (a, b) = (text[..p].iter().rev(), text[..i].iter().rev());
                    let n = a.zip(b).take(MOST).take_while(|(a, b)| a == b).count();
                    if n >= LEAST {
                        (len, next) = (n, p);
                    }
                }
            }
            let like = match len {
                0 => 0,
                _ => text[next] as u64 | (1 + (len > 7) as u64) << 8,
            };
            let class = match len {
                0 => 0,
                1..16 => 1,
                16..32 => 2,
                _ => 3,
            };
            // The last `n` bytes, and `n`.
            let recent = |n: u32| {
                let shift = 64 - 8 * n;
                hash(before >> shift << shift | n as u64)
            };
            let contexts = [
                0,
                (last as u32) << 24,
                recent(2),
                recent(3),
                recent(4),
                recent(6),
                hash((word as u64) << 32 | 9),
                hash(like << 32 | 13),
            ];
            let byte = text[i] as usize;
            // SAFETY: as the caller promises.
            let (high, low) = unsafe {
                let high = self.half::<K>(&contexts, 2 * class, 0, byte >> 4, ans);
                let low = self.half::<K>(&contexts, 2 * class + 1, 1 + high, byte & 15, ans);
                (high, low)
            };
            text[i] = (high << 4 | low) as u8;
        }
    }

    /// Codes the half `want` with the weights `set`. `k` is 0 for a high half, and
    /// for a low one the high one plus 1. Returns the half.
    ///
    /// # Safety
    /// The CPU must have the features of `K`, and `set` must be below 8 and `k`
    /// below 17.
    #[inline(always)]
    unsafe fn half<K: Kernel>(
        &mut self,
        contexts: &Contexts,
        set: usize,
        k: usize,
        want: usize,
        ans: &mut impl Ans,
    ) -> usize {
        debug_assert!(set < 8 && k < 17);
        // SAFETY: as the caller promises. A context shifted this far has no more
        // bits than its rows take, and so has what is mixed in. So all rows are
        // below `ROWS`, the length of the list.
        unsafe {
            let (at, tags) = K::find(contexts, k);
            if self.rows.len() < self.rows.capacity() {
                self.rows.push(at);
            }
            let rows = self.model.rows.as_mut_ptr();
            let rows = at.map(|r| {
                debug_assert!((r as usize) < ROWS);
                rows.add(r as usize)
            });
            let weights = self.model.weights.get_unchecked_mut(set);
            K::half(&rows, &tags, weights, |counts| ans.half(counts, want))
        }
    }
}

#[inline(always)]
fn hash(v: u64) -> u32 {
    (v.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as u32
}

/// Where the last place after these five bytes is noted.
#[inline(always)]
fn slot(five: u64) -> usize {
    (hash(five) >> (32 - PLACES_LOG)) as usize
}

/// The counts of all symbols.
trait Counts {
    /// Those of the symbols before `s`, and of `s`.
    fn of(&self, s: usize) -> [u16; 2];
    /// The symbol that has count `v`.
    fn find(&self, v: u16) -> usize;
}

/// One end of the coder.
trait Ans {
    /// Codes a half. The encoder is told what it is, and the decoder returns it.
    fn half(&mut self, counts: &impl Counts, want: usize) -> usize;
}

/// For the dictionary, which is known.
struct Learn;

impl Ans for Learn {
    #[inline(always)]
    fn half(&mut self, _: &impl Counts, want: usize) -> usize {
        want
    }
}

/// Lists what the coder will need, which goes through it from the last to the
/// first.
struct List<'a>(&'a mut Vec<[u16; 2]>);

impl Ans for List<'_> {
    #[inline(always)]
    fn half(&mut self, counts: &impl Counts, want: usize) -> usize {
        self.0.push(counts.of(want));
        want
    }
}

struct Source<'a> {
    state: u32,
    words: &'a [[u8; 2]],
    /// The next word. It may run past the end: the words after it are 0.
    at: usize,
}

impl Ans for Source<'_> {
    #[inline(always)]
    fn half(&mut self, counts: &impl Counts, _: usize) -> usize {
        let v = (self.state & ((1 << BITS) - 1)) as u16;
        let s = counts.find(v);
        let [before, of] = counts.of(s);
        self.state = of as u32 * (self.state >> BITS) + (v - before) as u32;
        if self.state < LOW {
            let w = self
                .words
                .get(self.at)
                .map_or(0, |w| u16::from_le_bytes(*w));
            self.state = self.state << 16 | w as u32;
            self.at += 1;
        }
        s
    }
}

/// Codes what is listed. Returns the state for the decoder to start from, and puts
/// the words it reads in `words`, the last one first.
fn code(list: &[[u16; 2]], words: &mut Vec<u16>) -> u32 {
    let mut state = LOW;
    for &[before, of] in list.iter().rev() {
        let of = of as u32;
        if state as u64 >= (of as u64) << (32 - BITS) {
            words.push(state as u16);
            state >>= 16;
        }
        state = (state / of) << BITS | (state % of + before as u32);
    }
    state
}

/// Compresses blocks. Keep one per thread to reuse its tables. They take no memory
/// until they are used.
pub(crate) struct Encoder {
    model: Option<Changed>,
    list: Vec<[u16; 2]>,
    words: Vec<u16>,
    fast_x86: bool,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            model: None,
            list: Vec::new(),
            words: Vec::new(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Appends the coded block for what `text` has after the dictionary to
    /// `dst`. Returns false, leaving `dst` as it was, if the block would take
    /// `max` bytes or more.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, text: &mut [u8], max: usize) -> bool {
        let model = self.model.get_or_insert_with(|| {
            self.list.reserve_exact(2 * dict::MOST);
            self.words.reserve_exact(2 * dict::MOST);
            Changed::new()
        });
        model.reset();
        self.list.clear();
        self.words.clear();
        model.code(text, dict::LEN, 1, &mut List(&mut self.list), self.fast_x86);
        let state = code(&self.list, &mut self.words);
        if 4 + 2 * self.words.len() >= max {
            return false;
        }
        dst.extend_from_slice(&state.to_le_bytes());
        dst.extend(self.words.iter().rev().flat_map(|w| w.to_le_bytes()));
        true
    }
}

/// Expands blocks. Keep one per thread to reuse its tables.
pub(crate) struct Decoder {
    model: Changed,
    fast_x86: bool,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Decoder {
            model: Changed::new(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Decodes the block `src` into what `text` has after the dictionary, which
    /// must be exactly the block's raw length.
    pub(crate) fn decode(&mut self, text: &mut [u8], src: &[u8]) -> Result<(), Error> {
        let (state, words) = src.split_first_chunk().ok_or(Error::Corrupt)?;
        let (words, odd) = words.as_chunks();
        let mut source = Source {
            state: u32::from_le_bytes(*state),
            words,
            at: 0,
        };
        if source.state < LOW || !odd.is_empty() {
            return Err(Error::Corrupt);
        }
        self.model.reset();
        (self.model).code(text, dict::LEN, 1, &mut source, self.fast_x86);
        if source.state != LOW || source.at != words.len() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// The first place that counts for a block at `from`, if it may refer to `reach` bytes
/// before it. All that a match is looked at is within those.
fn least(from: usize, reach: usize) -> usize {
    (from + MOST).saturating_sub(reach).max(1)
}

/// The longest body of a block of `raw` bytes that follows others. What the model has
/// learnt counts even where it saves nothing.
pub(crate) fn longest(raw: usize) -> usize {
    raw + raw / 16 + 16
}

/// What [`LinkedEncoder::encode`] makes of a block.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Coded {
    /// The model goes on from the block before.
    On,
    /// It starts over.
    Anew,
    /// There is no body: the block is better stored as it is, and the model has only
    /// taken note of its places.
    Not,
}

/// Compresses blocks that follow each other. What they are like is learnt once.
pub(crate) struct LinkedEncoder {
    model: Changed,
    list: Vec<[u16; 2]>,
    words: Vec<u16>,
    /// The model has seen a block that the decoder's has not.
    spoilt: bool,
    fast_x86: bool,
}

impl LinkedEncoder {
    pub(crate) fn new() -> Self {
        LinkedEncoder {
            model: Changed::lasting(),
            list: Vec::with_capacity(2 * dict::MOST),
            words: Vec::with_capacity(2 * dict::MOST),
            spoilt: false,
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Gets ready for the next frame.
    pub(crate) fn reset(&mut self) {
        self.model.start();
        self.spoilt = false;
    }

    /// See [`Changed::slide`].
    pub(crate) fn slide(&mut self, by: usize) {
        self.model.slide(by);
    }

    /// Learns from `text[from..]`, which the decoder has, as if it had been coded.
    pub(crate) fn learn(&mut self, text: &mut [u8], from: usize, reach: usize) {
        let least = least(from, reach);
        (self.model).code(text, from, least, &mut Learn, self.fast_x86);
    }

    /// Appends the coded block for `text[from..]`, which may refer to `reach` bytes
    /// before it, to `dst`.
    pub(crate) fn encode(
        &mut self,
        dst: &mut Vec<u8>,
        text: &mut [u8],
        from: usize,
        reach: usize,
    ) -> Coded {
        let least = least(from, reach);
        let (raw, places) = (text.len() - from, &self.model.model.places);
        if looks_random(&text[from..]) && !repeats(text, from, least, places) {
            self.model.note(text, from);
            return Coded::Not;
        }
        let coded = if self.spoilt { Coded::Anew } else { Coded::On };
        if self.spoilt {
            self.model.forget();
        }
        self.list.clear();
        self.words.clear();
        let list = &mut List(&mut self.list);
        self.model.code(text, from, least, list, self.fast_x86);
        let state = code(&self.list, &mut self.words);
        // All words have two bytes, so an odd length tells that the highest one of
        // the state, 0, is left out.
        let head = if state >> 24 == 0 { 3 } else { 4 };
        self.spoilt = head + 2 * self.words.len() > longest(raw);
        if self.spoilt {
            return Coded::Not;
        }
        dst.extend_from_slice(&state.to_le_bytes()[..head]);
        dst.extend(self.words.iter().rev().flat_map(|w| w.to_le_bytes()));
        coded
    }
}

/// Whether the bytes of `s` are about equally frequent. Says no to short blocks.
fn looks_random(s: &[u8]) -> bool {
    let n = s.len() as u64;
    if n < 512 {
        return false;
    }
    let mut counts = [0u32; 256];
    for &b in s {
        counts[b as usize] += 1;
    }
    // The chi-squared statistic, which is about 255 then, and hardly ever above 350.
    let squares: u64 = counts.iter().map(|&c| c as u64 * c as u64).sum();
    squares * 256 / n - n < 350
}

/// Whether at least 1/32 of `text[from..]` comes after eight bytes that were there
/// before.
fn repeats(text: &[u8], from: usize, least: usize, places: &[u32]) -> bool {
    let at = |i: usize| u64::from_le_bytes(*text[..i].last_chunk().unwrap());
    // Places in the block itself, one in `STEP`, counted from before it.
    const STEP: usize = 16;
    const LOG: u32 = 12;
    let mut own = [0u16; 1 << LOG];
    let mut n = 0;
    for i in from + 8..text.len() {
        let v = at(i);
        let p = places[slot(v >> 24)] as usize;
        let slot = &mut own[(hash(v) >> (32 - LOG)) as usize];
        let q = *slot as usize;
        n += (p >= least.max(8) && at(p) == v || q > 0 && at(from + q) == v) as usize;
        if i % STEP == 0 {
            *slot = (i - from) as u16;
        }
    }
    n > (text.len() - from) / 32
}

/// Expands blocks that follow each other.
pub(crate) struct LinkedDecoder {
    model: Changed,
    fast_x86: bool,
}

impl LinkedDecoder {
    /// A decoder that goes on after `text`.
    pub(crate) fn new(text: &[u8]) -> Self {
        let mut model = Changed::lasting();
        model.model.places.fill(0);
        model.note(text, 0);
        LinkedDecoder {
            model,
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Gets ready for the next frame.
    pub(crate) fn reset(&mut self) {
        self.model.start();
    }

    /// See [`Changed::slide`].
    pub(crate) fn slide(&mut self, by: usize) {
        self.model.slide(by);
    }

    /// Takes note of the block `text[from..]`, which had no body of this kind.
    pub(crate) fn note(&mut self, text: &[u8], from: usize) {
        self.model.note(text, from);
    }

    /// See [`LinkedEncoder::learn`].
    pub(crate) fn learn(&mut self, text: &mut [u8], from: usize, reach: usize) {
        let least = least(from, reach);
        (self.model).code(text, from, least, &mut Learn, self.fast_x86);
    }

    /// Decodes the block `src` into `text[from..]`. See [`LinkedEncoder::encode`].
    /// If it is `anew`, the model starts over first.
    pub(crate) fn decode(
        &mut self,
        text: &mut [u8],
        from: usize,
        reach: usize,
        src: &[u8],
        anew: bool,
    ) -> Result<(), Error> {
        if anew {
            self.model.forget();
        }
        let head = 4 - src.len() % 2;
        let (first, words) = src.split_at_checked(head).ok_or(Error::Corrupt)?;
        let mut state = [0; 4];
        state[..head].copy_from_slice(first);
        let mut source = Source {
            state: u32::from_le_bytes(state),
            words: words.as_chunks().0,
            at: 0,
        };
        if source.state < LOW {
            return Err(Error::Corrupt);
        }
        let least = least(from, reach);
        self.model
            .code(text, from, least, &mut source, self.fast_x86);
        if source.state != LOW || source.at != source.words.len() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// The parts that have a version for newer CPUs.
trait Kernel {
    /// The rows that predict a half, given `k` as in [`Changed::half`], and the tags
    /// they should have.
    ///
    /// # Safety
    /// The CPU must have what this is for, and `k` must be below 17.
    unsafe fn find(contexts: &Contexts, k: usize) -> ([u32; N], [u32; N]);

    /// Predicts a half, calls `code` with the counts to get it, and learns it.
    ///
    /// # Safety
    /// The CPU must have what this is for, and the rows must be valid.
    unsafe fn half(
        rows: &[*mut Row; N],
        tags: &[u32; N],
        weights: &mut [i16; N],
        code: impl FnOnce(&Self::Counts) -> usize,
    ) -> usize;

    type Counts: Counts;
}

/// The model as it is meant.
struct Plain;

/// The counts of each symbol, and of those before it.
struct Listed {
    of: [u16; 16],
    before: [u16; 16],
}

impl Counts for Listed {
    #[inline(always)]
    fn of(&self, s: usize) -> [u16; 2] {
        [self.before[s], self.of[s]]
    }
    #[inline(always)]
    fn find(&self, v: u16) -> usize {
        self.before[1..].iter().filter(|&&b| b <= v).count()
    }
}

/// The product of `a` and `b` out of 2^15, rounded.
#[inline(always)]
fn times(a: i16, b: i16) -> i16 {
    ((a as i32 * b as i32 + (1 << 14)) >> 15) as i16
}

impl Kernel for Plain {
    type Counts = Listed;

    #[inline(always)]
    unsafe fn find(contexts: &Contexts, k: usize) -> ([u32; N], [u32; N]) {
        let of = HALVES[k];
        (
            std::array::from_fn(|i| ((contexts[i] >> ROW_SHIFTS[i]) ^ of[i]) + STARTS[i]),
            std::array::from_fn(|i| {
                (contexts[i] >> TAG_SHIFTS[i]).wrapping_add(k as u32 * TAG_STEP) & 255
            }),
        )
    }

    #[inline(always)]
    unsafe fn half(
        rows: &[*mut Row; N],
        tags: &[u32; N],
        weights: &mut [i16; N],
        code: impl FnOnce(&Listed) -> usize,
    ) -> usize {
        let mut used = [0; N];
        let mut votes = [[0i16; 16]; N];
        let mut parts = [[0i16; 16]; N];
        for i in 0..N {
            // SAFETY: the caller vouches for the rows.
            let row = unsafe { (*rows[i]).0 };
            if row[0] as u16 as u32 >> 8 == tags[i] {
                used[i] = row[0] as usize & 255;
                votes[i][1..].copy_from_slice(&row[1..]);
            }
            parts[i] = votes[i].map(|v| times(v, weights[i]));
        }
        // Sums stop at the ends of 16 bits. So that it is the same everywhere, they
        // are made in this order.
        let add = |a: [i16; 16], b: [i16; 16]| std::array::from_fn(|s| a[s].saturating_add(b[s]));
        let [a, b, c, d, e, f, g, h] = parts;
        let sum: [i16; 16] = add(add(add(a, b), add(c, d)), add(add(e, f), add(g, h)));
        let most = sum.iter().fold(i16::MIN, |a, &b| a.max(b));
        let odds = sum.map(|x| {
            // How much less likely than the likeliest, in units of 1/16.
            let down = (most.saturating_sub(x) as u32 + 16).min((1 << 13) - 1) >> 5;
            (EXP[0][down as usize >> 4] as u32 * EXP[1][down as usize & 15] as u32) >> 16
        });
        let all = odds.iter().sum::<u32>();
        let scale = ((((1 << BITS) - 16) << 16) - 1) / all;
        let of = odds.map(|x| ((x * scale) >> 16) as u16 + 1);
        let mut counts = Listed {
            of,
            before: [0; 16],
        };
        for s in 1..16 {
            counts.before[s] = counts.before[s - 1] + of[s - 1];
        }
        // The last takes what is left.
        counts.of[15] = (1 << BITS) - counts.before[15];
        let symbol = code(&counts);
        // How far off each was, halved.
        let off: [i16; 16] = std::array::from_fn(|s| {
            let want = if s == symbol { i16::MAX } else { 0 };
            (want - of[s] as i16) >> 1
        });
        for i in 0..N {
            let of_all = off.iter().zip(&votes[i]);
            let slope = of_all.map(|(&a, &b)| a as i32 * b as i32).sum::<i32>();
            let step = (slope + (1 << (SLOW - 1))) >> SLOW;
            let step = step.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            weights[i] = weights[i].saturating_add(step).max(0);
            let rate = RATES[used[i]];
            let mut row = votes[i];
            for (v, x) in row.iter_mut().zip(&off) {
                *v = v.saturating_add(times(x - off[0], rate));
            }
            row[0] = (tags[i] << 8 | (used[i] as u32 + 1).min(255)) as i16;
            // SAFETY: as above.
            unsafe { (*rows[i]).0 = row };
        }
        symbol
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    /// Kernel for x86-64-v3. Its methods are only for code compiled for that.
    pub(super) struct V3;

    #[repr(C, align(32))]
    struct Aligned<T>(T);

    /// All but the first of a row.
    static VOTES: Row = {
        let mut r = Row([-1; 16]);
        r.0[0] = 0;
        r
    };
    static ZERO: Row = Row([0; 16]);

    /// A row that wants symbol `s` starts `s` before the middle.
    static WANT: [i16; 32] = {
        let mut w = [0; 32];
        w[16] = i16::MAX;
        w
    };

    /// The low bytes of [`EXP`], and the high ones.
    static EXP_BYTES: [[[u8; 16]; 2]; 2] = {
        let mut t = [[[0; 16]; 2]; 2];
        let mut i = 0;
        while i < 32 {
            let [low, high] = EXP[i / 16][i % 16].to_le_bytes();
            t[i / 16][0][i % 16] = low;
            t[i / 16][1][i % 16] = high;
            i += 1;
        }
        t
    };

    /// How many counts each symbol and those before it have. For the last this is
    /// 2^15, which is negative here.
    pub(super) struct Vectors(__m256i);

    impl Counts for Vectors {
        #[inline(always)]
        fn of(&self, s: usize) -> [u16; 2] {
            debug_assert!(s < 16);
            let mut to = Aligned([0u16; 32]);
            // SAFETY: only the kernel makes this, so the CPU has AVX2. The vector
            // goes to the second half of the list.
            unsafe { _mm256_store_si256(to.0.as_mut_ptr().add(16).cast(), self.0) };
            let (before, to) = (to.0[15 + (s & 15)], to.0[16 + (s & 15)]);
            [before, to - before]
        }
        #[inline(always)]
        fn find(&self, v: u16) -> usize {
            // SAFETY: as above.
            let more = unsafe {
                let more = _mm256_cmpgt_epi16(self.0, _mm256_set1_epi16(v as i16));
                _mm256_movemask_epi8(more) as u32
            };
            // None is found for the last.
            (more | 3 << 30).trailing_zeros() as usize / 2
        }
    }

    /// Looks the bytes of `i` up in `t`: the low byte of each 16 bits in the first
    /// half, and the high one in the second.
    #[inline(always)]
    unsafe fn look_up(t: &[[u8; 16]; 2], i: __m256i) -> __m256i {
        // SAFETY: the caller has AVX2, and the tables are as long as a vector.
        unsafe {
            let [low, high] = [&t[0], &t[1]]
                .map(|t| _mm256_broadcastsi128_si256(_mm_loadu_si128(t.as_ptr().cast())));
            let i = _mm256_or_si256(i, _mm256_slli_epi16::<8>(i));
            let (low, high) = (_mm256_shuffle_epi8(low, i), _mm256_shuffle_epi8(high, i));
            _mm256_blendv_epi8(low, high, _mm256_set1_epi16(!0xff))
        }
    }

    impl Kernel for V3 {
        type Counts = Vectors;

        #[inline(always)]
        unsafe fn find(contexts: &Contexts, k: usize) -> ([u32; N], [u32; N]) {
            static SHIFTS: [[u32; N]; 3] = [ROW_SHIFTS, TAG_SHIFTS, STARTS];
            // SAFETY: the caller has AVX2, and all lists are as long as a vector.
            unsafe {
                let load = |p: &[u32; N]| _mm256_loadu_si256(p.as_ptr().cast());
                let of = load(contexts);
                let at = _mm256_srlv_epi32(of, load(&SHIFTS[0]));
                let at = _mm256_xor_si256(at, load(HALVES.get_unchecked(k)));
                let at = _mm256_add_epi32(at, load(&SHIFTS[2]));
                let tags = _mm256_srlv_epi32(of, load(&SHIFTS[1]));
                let tags = _mm256_add_epi32(tags, _mm256_set1_epi32((k as u32 * TAG_STEP) as i32));
                let tags = _mm256_and_si256(tags, _mm256_set1_epi32(255));
                let (mut a, mut b) = ([0; N], [0; N]);
                _mm256_storeu_si256(a.as_mut_ptr().cast(), at);
                _mm256_storeu_si256(b.as_mut_ptr().cast(), tags);
                (a, b)
            }
        }

        #[inline(always)]
        unsafe fn half(
            rows: &[*mut Row; N],
            tags: &[u32; N],
            weights: &mut [i16; N],
            code: impl FnOnce(&Vectors) -> usize,
        ) -> usize {
            // SAFETY: the caller has AVX2 and vouches for the rows, which are
            // aligned. Counts of use and symbols are in range by their bits.
            unsafe {
                let only = _mm256_load_si256(VOTES.0.as_ptr().cast());
                macro_rules! each {
                    (|$i:ident| $e:expr) => {
                        [
                            { const $i: usize = 0; $e }, { const $i: usize = 1; $e },
                            { const $i: usize = 2; $e }, { const $i: usize = 3; $e },
                            { const $i: usize = 4; $e }, { const $i: usize = 5; $e },
                            { const $i: usize = 6; $e }, { const $i: usize = 7; $e },
                        ]
                    };
                }
                let all = |x: i16| _mm256_set1_epi16(x);
                // The tag and the count of each, then what it says.
                let heads = each!(|I| rows[I].cast::<u16>().read() as u32);
                let used = each!(|I| select_unpredictable(
                    heads[I] >> 8 == tags[I],
                    (rows[I].cast_const(), heads[I] & 255),
                    (&raw const ZERO, 0)
                ));
                let votes = each!(|I| _mm256_and_si256(_mm256_load_si256(used[I].0.cast()), only));
                let w = weights.as_mut_ptr();
                let t = each!(|I| _mm256_mulhrs_epi16(votes[I], all(*w.add(I))));
                let add = |a, b| _mm256_adds_epi16(a, b);
                let sum = add(
                    add(add(t[0], t[1]), add(t[2], t[3])),
                    add(add(t[4], t[5]), add(t[6], t[7])),
                );
                // There is an instruction only for the least of eight.
                let halves = [
                    _mm256_castsi256_si128(sum),
                    _mm256_extracti128_si256::<1>(sum),
                ];
                let most = _mm_max_epi16(halves[0], halves[1]);
                let flip = _mm_set1_epi16(i16::MAX);
                let most = _mm_xor_si128(_mm_minpos_epu16(_mm_xor_si128(most, flip)), flip);
                let down = _mm256_subs_epi16(_mm256_broadcastw_epi16(most), sum);
                let down = _mm256_min_epu16(_mm256_add_epi16(down, all(16)), all((1 << 13) - 1));
                let down = _mm256_srli_epi16::<5>(down);
                let odds = _mm256_mulhi_epu16(
                    look_up(&EXP_BYTES[0], _mm256_srli_epi16::<4>(down)),
                    look_up(&EXP_BYTES[1], _mm256_and_si256(down, all(15))),
                );
                // Their sum: that of the low bytes and that of the high ones.
                let none = _mm256_setzero_si256();
                let low = _mm256_sad_epu8(_mm256_and_si256(odds, all(255)), none);
                let high = _mm256_sad_epu8(_mm256_srli_epi16::<8>(odds), none);
                let z = _mm256_add_epi64(low, _mm256_slli_epi64::<8>(high));
                let z = _mm_add_epi64(_mm256_castsi256_si128(z), _mm256_extracti128_si256::<1>(z));
                let z = (_mm_cvtsi128_si64(z) + _mm_extract_epi64::<1>(z)) as u32;
                let scale = ((((1 << BITS) - 16) << 16) - 1) / z;
                let of = _mm256_mulhi_epu16(odds, all(scale as i16));
                let of = _mm256_add_epi16(of, all(1));
                let to = _mm256_add_epi16(of, _mm256_slli_si256::<2>(of));
                let to = _mm256_add_epi16(to, _mm256_slli_si256::<4>(to));
                let to = _mm256_add_epi16(to, _mm256_slli_si256::<8>(to));
                // The sum of the lower half goes to all of the upper one.
                let lower = _mm256_permute2x128_si256::<0x08>(to, to);
                let to = _mm256_add_epi16(to, _mm256_shuffle_epi8(lower, all(0x0f0e)));
                // What is left belongs to the last.
                let to = _mm256_insert_epi16::<15>(to, i16::MIN);
                let symbol = code(&Vectors(to));
                let want = WANT.as_ptr().add(16 - (symbol & 15));
                let want = _mm256_loadu_si256(want.cast());
                let off = _mm256_srai_epi16::<1>(_mm256_sub_epi16(want, of));
                let slopes = each!(|I| _mm256_madd_epi16(off, votes[I]));
                let pairs = |a, b| _mm256_hadd_epi32(a, b);
                let a = pairs(pairs(slopes[0], slopes[1]), pairs(slopes[2], slopes[3]));
                let b = pairs(pairs(slopes[4], slopes[5]), pairs(slopes[6], slopes[7]));
                let slopes = _mm256_add_epi32(
                    _mm256_permute2x128_si256::<0x20>(a, b),
                    _mm256_permute2x128_si256::<0x31>(a, b),
                );
                let half = _mm256_set1_epi32(1 << (SLOW - 1));
                let steps = _mm256_srai_epi32::<{ SLOW as i32 }>(_mm256_add_epi32(slopes, half));
                let steps = _mm_packs_epi32(
                    _mm256_castsi256_si128(steps),
                    _mm256_extracti128_si256::<1>(steps),
                );
                let new = _mm_adds_epi16(_mm_loadu_si128(w.cast()), steps);
                _mm_storeu_si128(w.cast(), _mm_max_epi16(new, _mm_setzero_si128()));
                let first = _mm256_broadcastw_epi16(_mm256_castsi256_si128(off));
                let off = _mm256_sub_epi16(off, first);
                each!(|I| {
                    let n = used[I].1;
                    let rate = all(*RATES.get_unchecked(n as usize));
                    let row = _mm256_adds_epi16(votes[I], _mm256_mulhrs_epi16(off, rate));
                    _mm256_store_si256(rows[I].cast(), row);
                    let head = tags[I] << 8 | (n + 1).min(255);
                    rows[I].cast::<u16>().write(head as u16);
                });
                symbol
            }
        }
    }
}
