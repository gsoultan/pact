//! Splits text whose lines are much alike, such as logs, into parts that are more so.
//!
//! A line is a template with variables in it, which are runs of letters and digits with
//! at least one digit. Most of them are what the same place had in the last line with that
//! template, or what came after the same variables before, and most numbers are close to
//! one before. What is left goes into a stream for each kind, ordered by template and
//! place, so that like is next to like. The streams are then compressed as any block is.
//!
//! Both sides go through the lines and learn in the same way.

use crate::{Error, varint};

/// The streams that a block is split into: the templates, and how often each comes up.
pub(crate) const STREAMS: usize = 19;
const TEXTS: usize = 0;
const TIMES: usize = 1;
/// How the template of each line is found, and the numbers of those that are not predicted.
const NEXT: usize = 2;
const IDS: usize = 3;
/// How each variable is found, by template and place, and what belongs to that.
const CODES: usize = 4;
const NUMBERS: usize = 5;
const PLANES: usize = 6;
const WORDS: usize = PLANES + 8;
const KNOWN: usize = WORDS + 1;
const KNOWN_HIGH: usize = KNOWN + 1;
const BYTES: usize = KNOWN_HIGH + 1;
const LENGTHS: usize = BYTES + 1;

/// What stands for a variable in a template.
const HOLE: u8 = 1;
/// The most bytes of a variable, and of a block, so that both fit in 32 bits.
const MOST: usize = 127;
pub(crate) const MAX_LOG: u32 = 25;
/// A block has at most a variable for this many bytes, and places in templates.
const PER_VARIABLE: usize = 4;
const PER_SLOT: usize = 32;
const MAX_TEMPLATES: usize = 1 << 16;
/// The most digits of a number. Those above `i64::MAX` are none.
const DIGITS: usize = 19;
/// Differences from here on take bytes of their own.
const FAR: u64 = 224;

// How a template is found: after the two before it, after the one, by its number, or it
// is the next new one.
const AFTER_TWO: u8 = 0;
const AFTER_ONE: u8 = 1;
const BY_ID: u8 = 2;
const NEW: u8 = 3;

// How a variable is found: as after the two before it, as the last one in its place, as a
// number with as many digits or without zeros in front, as a word that came up before, or
// written out, for 36 digits of a UUID and other hexadecimal digits with four bits each.
const AFTER: u8 = 0;
const SAME: u8 = 1;
const NUMBER: u8 = 2;
const SHORT_NUMBER: u8 = 3;
const KNOWN_WORD: u8 = 4;
const WORD: u8 = 5;
const UUID: u8 = 6;
const HEX: u8 = 7;

const M: u64 = 0x9E37_79B1_85EB_CA87;
const AFTER_LOG: u32 = 18;
const NEXT_LOG: u32 = 12;
const PLACES: usize = 256;

/// Some bytes of a block: where they start, and in the low seven bits how many they are.
#[derive(Clone, Copy, Default)]
struct Span(u32);

impl Span {
    #[inline(always)]
    fn new(at: usize, len: usize) -> Self {
        Span((at << 7 | len) as u32)
    }
    #[inline(always)]
    fn at(self) -> usize {
        self.0 as usize >> 7
    }
    #[inline(always)]
    fn len(self) -> usize {
        self.0 as usize & MOST
    }
    #[inline(always)]
    fn of(self, s: &[u8]) -> &[u8] {
        &s[self.at()..][..self.len()]
    }
}

/// What is known about one place in one template.
#[derive(Clone, Copy)]
struct Slot {
    /// What was there last: where, its hash, and the number that it is or -1.
    last: Span,
    hash: u32,
    number: i64,
    /// How far off each guess for a number was lately.
    off: [u16; GUESSES],
    /// Where its next code is, and what belongs to that.
    code: u32,
    arg: u32,
}

impl Slot {
    const NEW: Self = Slot {
        last: Span(0),
        hash: 0,
        number: -1,
        off: [0; GUESSES],
        code: 0,
        arg: 0,
    };
}

const GUESSES: usize = 3;

/// The number that `v` is, or -1.
#[inline(always)]
fn number(v: &[u8]) -> i64 {
    if v.len() > DIGITS {
        return -1;
    }
    let mut n = 0u64;
    for &c in v {
        let d = c.wrapping_sub(b'0');
        if d > 9 {
            return -1;
        }
        n = n * 10 + d as u64;
    }
    i64::try_from(n).unwrap_or(-1)
}

#[inline(always)]
fn eight(v: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(*v[at..].first_chunk().unwrap())
}

#[inline(always)]
fn hash(v: &[u8]) -> u32 {
    let n = v.len();
    let (a, b) = if n >= 8 {
        (eight(v, 0), eight(v, n - 8))
    } else if n >= 4 {
        let four = |at: usize| u32::from_le_bytes(*v[at..].first_chunk().unwrap()) as u64;
        (four(0), four(n - 4))
    } else if n > 0 {
        (v[0] as u64 | (v[n / 2] as u64) << 8, v[n - 1] as u64)
    } else {
        (0, 0)
    };
    let x = (a ^ (n as u64) << 56).wrapping_mul(M) ^ b;
    ((x ^ x >> 32).wrapping_mul(M) >> 32) as u32
}

#[inline(always)]
fn is(s: &[u8], a: Span, x: &[u8]) -> bool {
    let n = x.len();
    if a.len() != n {
        return false;
    }
    let y = a.of(s);
    if n < 8 {
        return x.iter().zip(y).all(|(a, b)| a == b);
    }
    let mut i = 0;
    while i + 8 < n {
        if eight(x, i) != eight(y, i) {
            return false;
        }
        i += 8;
    }
    eight(x, n - 8) == eight(y, n - 8)
}

/// What both sides learn.
#[derive(Default)]
struct Model {
    slots: Vec<Slot>,
    /// Where the slots of each template start, and after the last where they end.
    first: Vec<u32>,
    /// What a variable was after the two before it.
    after: Vec<Span>,
    /// The template after the last two, and after the last one.
    two: Vec<u32>,
    one: Vec<u32>,
    ids: [u32; 2],
    /// The last number that was the first, second and so on variable of a line, and the
    /// last of each length in this line.
    places: Vec<i64>,
    lengths: [i64; DIGITS + 1],
    /// What was written out, in order.
    words: Vec<Span>,
}

impl Model {
    fn start(&mut self) {
        self.slots.clear();
        self.first.clear();
        self.first.push(0);
        self.after.clear();
        self.after.resize(1 << AFTER_LOG, Span(0));
        for t in [&mut self.two, &mut self.one] {
            t.clear();
            t.resize(1 << NEXT_LOG, 0);
        }
        self.ids = [0; 2];
        self.places.clear();
        self.places.resize(PLACES, 0);
        self.words.clear();
    }

    /// Where the tables have the next template.
    #[inline(always)]
    fn next(&self) -> [usize; 2] {
        let [a, b] = self.ids;
        let one = b.wrapping_mul(0x9E37_79B1);
        let two = a.wrapping_mul(0x85EB_CA77) ^ one;
        [two, one].map(|h| (h >> (32 - NEXT_LOG)) as usize)
    }

    /// Starts a line with a template.
    #[inline(always)]
    fn take(&mut self, next: [usize; 2], id: u32) {
        self.two[next[0]] = id;
        self.one[next[1]] = id;
        self.ids = [self.ids[1], id];
        self.lengths = [-1; DIGITS + 1];
    }

    #[inline(always)]
    fn key(slot: usize, before: [u32; 2]) -> usize {
        let x = (slot as u64).wrapping_mul(M);
        let x = x ^ (before[0] as u64 | (before[1] as u64) << 32);
        ((x ^ x >> 31).wrapping_mul(M) >> (64 - AFTER_LOG)) as usize
    }

    /// The guesses for a number, and the one to use: the last in this slot, the last in this
    /// place of any line, or the last in this line that has as many digits as the first.
    #[inline(always)]
    fn guesses(&self, slot: &Slot, place: usize) -> ([i64; GUESSES], usize) {
        let like = self.lengths[slot.last.len().min(DIGITS)];
        let like = if like < 0 { slot.number } else { like };
        let [a, b, c] = slot.off;
        let pick = if a <= b && a <= c {
            0
        } else if b <= c {
            1
        } else {
            2
        };
        ([slot.number, self.places[place % PLACES], like], pick)
    }

    /// Notes the number at a place, if it is one.
    #[inline(always)]
    fn note(&mut self, place: usize, n: i64, len: usize) {
        if n >= 0 {
            self.places[place % PLACES] = n;
            self.lengths[len] = n;
        }
    }
}

/// Takes note of how far off the guesses for `n` were.
#[inline(always)]
fn learn(off: &mut [u16; GUESSES], guesses: [i64; GUESSES], n: i64) {
    for (o, g) in off.iter_mut().zip(guesses) {
        let bits = 64 - ((n - g).unsigned_abs() + 1).leading_zeros();
        *o = *o - (*o >> 3) + (bits << 4) as u16;
    }
}

/// For each byte of a block a bit: whether it can be in a variable, whether it is a digit
/// or ends a line, and whether it ends a line.
#[derive(Default)]
struct Bits {
    run: Vec<u64>,
    digit: Vec<u64>,
    end: Vec<u64>,
}

/// For a byte: whether it can be in a variable, is a digit, and ends a line.
const KINDS: [u8; 256] = {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        let c = i as u8;
        let digit = c.is_ascii_digit() || c == HOLE;
        let run = digit || c.is_ascii_alphabetic() || matches!(c, b'-' | b'_') || c >= 128;
        t[i] = run as u8 | (digit as u8) << 1 | ((c == b'\n') as u8) << 2;
        i += 1;
    }
    t
};

fn kinds(s: &[u8]) -> [u64; 3] {
    let mut m = [0; 3];
    for (i, &c) in s.iter().enumerate() {
        let k = KINDS[c as usize] as u64;
        for (q, m) in m.iter_mut().enumerate() {
            *m |= (k >> q & 1) << i;
        }
    }
    m
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::HOLE;
    use std::arch::x86_64::*;

    /// The same as [`kinds`](super::kinds) for 64 bytes.
    #[inline]
    #[target_feature(enable = "avx2")]
    pub(super) fn kinds(s: &[u8; 64]) -> [u64; 3] {
        let mut m = [0; 3];
        for (i, half) in s.as_chunks::<32>().0.iter().enumerate() {
            // SAFETY: there are 32 bytes.
            let x = unsafe { _mm256_loadu_si256(half.as_ptr().cast()) };
            let is = |c: u8| _mm256_cmpeq_epi8(x, _mm256_set1_epi8(c as i8));
            // Signed comparisons: bytes from 128 on are below all others.
            let above = |x, c: u8| _mm256_cmpgt_epi8(x, _mm256_set1_epi8(c as i8 - 1));
            let below = |x, c: u8| _mm256_cmpgt_epi8(_mm256_set1_epi8(c as i8 + 1), x);
            let within = |x, a, b| _mm256_and_si256(above(x, a), below(x, b));
            let or = |a, b| _mm256_or_si256(a, b);
            let digit = or(within(x, b'0', b'9'), is(HOLE));
            let lower = or(x, _mm256_set1_epi8(32));
            let letter = within(lower, b'a', b'z');
            let run = or(or(digit, letter), or(or(is(b'-'), is(b'_')), x));
            for (m, v) in m.iter_mut().zip([run, digit, is(b'\n')]) {
                *m |= (_mm256_movemask_epi8(v) as u32 as u64) << (32 * i);
            }
        }
        m
    }
}

impl Bits {
    /// Finds the bits for `s`, and ends with a line.
    fn find(&mut self, s: &[u8], fast_x86: bool) {
        let n = s.len() / 64 + 2;
        for v in [&mut self.run, &mut self.digit, &mut self.end] {
            v.clear();
            v.reserve(n);
        }
        let (blocks, rest) = s.as_chunks::<64>();
        let mut put = |[run, digit, end]: [u64; 3]| {
            self.run.push(run);
            self.digit.push(digit | end);
            self.end.push(end);
        };
        for b in blocks {
            put(match fast_x86 {
                // SAFETY: `fast_x86` is set only on CPUs with AVX2.
                #[cfg(target_arch = "x86_64")]
                true => unsafe { x86::kinds(b) },
                _ => kinds(b),
            });
        }
        let mut last = kinds(rest);
        // The block ends its last line, and no run goes on for ever.
        last[1] |= 1 << rest.len();
        last[2] |= 1 << rest.len();
        put(last);
        put([0; 3]);
    }
}

/// The first bit from `i` on that is set in `bits` xor `not`. There has to be one.
#[inline(always)]
fn first(bits: &[u64], not: u64, i: usize) -> usize {
    let mut q = i / 64;
    let mut w = (bits[q] ^ not) & (!0 << (i % 64));
    while w == 0 {
        q += 1;
        w = bits[q] ^ not;
    }
    q * 64 + w.trailing_zeros() as usize
}

const TABLE_LOG: u32 = 17;
/// How many places of the table of words are tried.
const TRIES: usize = 8;

/// Splits blocks. Keeps its memory.
pub(crate) struct Split {
    model: Model,
    bits: Bits,
    /// Where each template ends in its stream.
    ends: Vec<u32>,
    /// The numbers of templates and words, plus 1, by their hash.
    templates: Vec<u32>,
    words: Vec<u32>,
    template: Vec<u8>,
    vars: Vec<Span>,
    times: Vec<u32>,
    /// How each variable is found, in order of the text: the slot above three bits of code.
    found: Vec<u32>,
    args: Vec<u64>,
    /// The codes' arguments, by slot.
    sorted: Vec<u64>,
    pub(crate) streams: [Vec<u8>; STREAMS],
    fast_x86: bool,
}

fn nibble(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => 16,
    }
}

fn is_hyphen(i: usize) -> bool {
    matches!(i, 8 | 13 | 18 | 23)
}

/// How to write out a word.
fn write_as(v: &[u8]) -> u8 {
    let n = v.len();
    if n == 36
        && (v.iter().enumerate()).all(|(i, &c)| match is_hyphen(i) {
            true => c == b'-',
            false => nibble(c) < 16,
        })
    {
        UUID
    } else if n >= 16 && n.is_multiple_of(2) && v.iter().all(|&c| nibble(c) < 16) {
        HEX
    } else {
        WORD
    }
}

/// Appends hexadecimal digits with four bits each.
fn pack(v: &[u8], dst: &mut Vec<u8>) {
    for d in v.as_chunks::<2>().0 {
        dst.push(nibble(d[0]) << 4 | nibble(d[1]));
    }
}

impl Split {
    pub(crate) fn new() -> Self {
        Split {
            model: Model::default(),
            bits: Bits::default(),
            ends: Vec::new(),
            templates: Vec::new(),
            words: Vec::new(),
            template: Vec::new(),
            vars: Vec::new(),
            times: Vec::new(),
            found: Vec::new(),
            args: Vec::new(),
            sorted: Vec::new(),
            streams: Default::default(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Splits `s` into `self.streams`. Returns false if its lines are not alike enough for
    /// that to be of use.
    pub(crate) fn split(&mut self, s: &[u8]) -> bool {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.split_x86(s) },
            _ => self.split_any(s),
        }
    }

    /// [`split_any`](Self::split_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2, LZCNT and POPCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    unsafe fn split_x86(&mut self, s: &[u8]) -> bool {
        self.split_any(s)
    }

    #[inline(always)]
    fn split_any(&mut self, s: &[u8]) -> bool {
        if s.len() > 1 << MAX_LOG {
            return false;
        }
        self.model.start();
        self.streams.iter_mut().for_each(Vec::clear);
        for t in [&mut self.templates, &mut self.words] {
            t.clear();
            t.resize(1 << TABLE_LOG, 0);
        }
        self.ends.clear();
        self.ends.push(0);
        self.times.clear();
        self.found.clear();
        self.args.clear();
        self.bits.find(s, self.fast_x86);
        let mut at = 0;
        while at <= s.len() {
            let end = first(&self.bits.end, 0, at);
            self.cut(s, at, end);
            let Some(slots) = self.find_template() else {
                return false;
            };
            self.find_variables(s, slots);
            // At first there is much to learn.
            if !self.pays(end + (1 << 21)) {
                return false;
            }
            at = end + 1;
        }
        if !self.pays(s.len()) {
            return false;
        }
        self.write(s);
        // No more than that is ever appended for them.
        let n: usize = self.streams.iter().map(Vec::len).sum();
        n + n / 1024 + 1024 < s.len()
    }

    /// Whether `n` bytes may have that many templates and variables.
    #[inline(always)]
    fn pays(&self, n: usize) -> bool {
        self.streams[TEXTS].len() <= n / 2
            && self.found.len() <= n / PER_VARIABLE
            && self.model.slots.len() <= n / PER_SLOT
    }

    /// Finds the variables of a line, and its template.
    #[inline(always)]
    fn cut(&mut self, s: &[u8], at: usize, end: usize) {
        self.template.clear();
        self.vars.clear();
        // What is before `done` is in the template.
        let (mut i, mut done) = (at, at);
        loop {
            i = first(&self.bits.digit, 0, i);
            if i >= end {
                break;
            }
            let from = start(&self.bits.run, i).max(done);
            let to = first(&self.bits.run, !0, i).min(from + MOST);
            let mut stop = to;
            if from == i {
                // A number with its unit, which stays in the template.
                let n = first(&self.bits.digit, !0, i);
                let unit = s.get(n..to).unwrap_or(&[]);
                if matches!(unit.len(), 1 | 2) && unit.iter().all(u8::is_ascii_lowercase) {
                    stop = n;
                }
            }
            self.template.extend_from_slice(&s[done..from]);
            self.template.push(HOLE);
            self.vars.push(Span::new(from, stop - from));
            (i, done) = (to, stop);
        }
        self.template.extend_from_slice(&s[done..end]);
    }

    /// Writes down which template it is, and returns its first slot, or None if there are
    /// too many.
    #[inline(always)]
    fn find_template(&mut self) -> Option<usize> {
        let t = &self.template[..];
        let mut h = t.len() as u64;
        let (eights, rest) = t.as_chunks::<8>();
        for &c in eights {
            h = (h ^ u64::from_le_bytes(c)).wrapping_mul(M);
            h ^= h >> 32;
        }
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        h = (h ^ u64::from_le_bytes(last)).wrapping_mul(M);
        let mut slot = (h >> (64 - TABLE_LOG)) as usize;
        let texts = &mut self.streams[TEXTS];
        let m = &mut self.model;
        let id = loop {
            let id = self.templates[slot] as usize;
            if id == 0 {
                break None;
            }
            let [a, b] = [self.ends[id - 1], self.ends[id]].map(|n| n as usize);
            if texts[a..b - 1] == *t {
                break Some(id as u32 - 1);
            }
            slot = (slot + 1) % (1 << TABLE_LOG);
        };
        let next = m.next();
        let (how, id) = match id {
            Some(id) if m.two[next[0]] == id => (AFTER_TWO, id),
            Some(id) if m.one[next[1]] == id => (AFTER_ONE, id),
            Some(id) => {
                self.streams[IDS].extend_from_slice(&(id as u16).to_le_bytes());
                (BY_ID, id)
            }
            None => {
                let id = self.times.len();
                if id == MAX_TEMPLATES {
                    return None;
                }
                texts.extend_from_slice(t);
                texts.push(b'\n');
                self.ends.push(texts.len() as u32);
                self.templates[slot] = id as u32 + 1;
                self.times.push(0);
                let to = m.slots.len() + self.vars.len();
                m.slots.resize(to, Slot::NEW);
                m.first.push(to as u32);
                (NEW, id as u32)
            }
        };
        self.streams[NEXT].push(how);
        m.take(next, id);
        self.times[id as usize] += 1;
        Some(m.first[id as usize] as usize)
    }

    /// Writes down how the variables of a line are found.
    #[inline(always)]
    fn find_variables(&mut self, s: &[u8], slots: usize) {
        let m = &mut self.model;
        let mut before = [0; 2];
        for (place, &v) in self.vars.iter().enumerate() {
            let i = slots + place;
            let slot = m.slots[i];
            let x = v.of(s);
            if is(s, slot.last, x) {
                self.found.push((i as u32) << 3 | SAME as u32);
                m.note(place, slot.number, x.len());
                m.slots[i].last = v;
                before = [slot.hash, before[0]];
                continue;
            }
            let (h, n) = (hash(x), number(x));
            let key = Model::key(i, before);
            let (code, arg) = if is(s, m.after[key], x) {
                (AFTER, None)
            } else if n >= 0
                && slot.number >= 0
                && (x.len() == slot.last.len() || x[0] != b'0' || x.len() == 1)
            {
                let (g, pick) = m.guesses(&slot, place);
                learn(&mut m.slots[i].off, g, n);
                let d = n - g[pick];
                let code = match x.len() < slot.last.len() {
                    true => SHORT_NUMBER,
                    false => NUMBER,
                };
                (code, Some((d << 1 ^ d >> 63) as u64))
            } else {
                let (code, arg) = find_word(&mut self.words, &mut m.words, s, v, h);
                (code, Some(arg))
            };
            self.found.push((i as u32) << 3 | code as u32);
            self.args.extend(arg);
            m.note(place, n, x.len());
            m.after[key] = v;
            let slot = &mut m.slots[i];
            (slot.last, slot.hash, slot.number) = (v, h, n);
            before = [h, before[0]];
        }
    }

    /// Puts what was found into streams, in order of slots.
    fn write(&mut self, s: &[u8]) {
        let st = &mut self.streams;
        for &n in &self.times {
            varint::put(&mut st[TIMES], n as u64);
        }
        let slots = &mut self.model.slots;
        for s in slots.iter_mut() {
            (s.code, s.arg) = (0, 0);
        }
        for f in &self.found {
            let s = &mut slots[(f >> 3) as usize];
            s.code += 1;
            s.arg += (f & 7 >= NUMBER as u32) as u32;
        }
        let (mut code, mut arg) = (0, 0);
        for s in slots.iter_mut() {
            (s.code, code) = (code, code + s.code);
            (s.arg, arg) = (arg, arg + s.arg);
        }
        let mut codes = std::mem::take(&mut st[CODES]);
        codes.resize(code as usize, 0);
        self.sorted.clear();
        self.sorted.resize(arg as usize, 0);
        let mut args = self.args.iter();
        for f in &self.found {
            let s = &mut slots[(f >> 3) as usize];
            let code = (f & 7) as u8;
            codes[s.code as usize] = code;
            s.code += 1;
            if code >= NUMBER {
                self.sorted[s.arg as usize] = *args.next().unwrap();
                s.arg += 1;
            }
        }
        let coded = codes.iter().filter(|&&c| c >= NUMBER);
        for (&code, &arg) in coded.zip(&self.sorted) {
            let x = || Span(arg as u32).of(s);
            match code {
                NUMBER | SHORT_NUMBER if arg < FAR => st[NUMBERS].push(arg as u8),
                NUMBER | SHORT_NUMBER => {
                    let n = (71 - arg.leading_zeros()) as usize / 8;
                    st[NUMBERS].push(FAR as u8 + n as u8 - 1);
                    for (q, b) in arg.to_le_bytes().into_iter().enumerate().take(n) {
                        st[PLANES + q].push(b);
                    }
                }
                KNOWN_WORD => {
                    st[KNOWN].extend_from_slice(&(arg as u16).to_le_bytes());
                    st[KNOWN_HIGH].push((arg >> 16) as u8);
                }
                WORD => {
                    st[WORDS].extend_from_slice(x());
                    st[WORDS].push(b'\n');
                }
                UUID => {
                    let x = x();
                    for part in [&x[..8], &x[9..13], &x[14..18], &x[19..23], &x[24..]] {
                        pack(part, &mut st[BYTES]);
                    }
                }
                _ => {
                    st[LENGTHS].push(x().len() as u8);
                    pack(x(), &mut st[BYTES]);
                }
            }
        }
        st[CODES] = codes;
    }
}

/// The first of the bits before `i`, which is set, that are all set.
#[inline(always)]
fn start(bits: &[u64], i: usize) -> usize {
    let mut q = i / 64;
    // Those after `i` count as set.
    let mut w = !bits[q] & !(!0 << (i % 64));
    while w == 0 {
        if q == 0 {
            return 0;
        }
        q -= 1;
        w = !bits[q];
    }
    q * 64 + 64 - w.leading_zeros() as usize
}

/// Finds the word `v`, with hash `h`, among those that were written out, or takes it in.
/// Returns the code for it and what belongs to that.
#[inline(always)]
fn find_word(table: &mut [u32], words: &mut Vec<Span>, s: &[u8], v: Span, h: u32) -> (u8, u64) {
    let mut t = (h >> (32 - TABLE_LOG)) as usize;
    for _ in 0..TRIES {
        let id = table[t] as usize;
        if id == 0 {
            break;
        }
        if is(s, words[id - 1], v.of(s)) {
            return (KNOWN_WORD, id as u64 - 1);
        }
        t = (t + 1) % (1 << TABLE_LOG);
    }
    // There are never more than three bytes can number, as `pays` sees to it.
    words.push(v);
    table[t] = words.len() as u32;
    (write_as(v.of(s)), v.0 as u64)
}

/// Puts blocks together again. Keeps its memory.
pub(crate) struct Join {
    model: Model,
    args: Vec<u64>,
    /// The parts of all templates, which end at a variable or at the end: where they start
    /// and how long they are.
    parts: Vec<(u32, u32)>,
    pub(crate) streams: [Vec<u8>; STREAMS],
    fast_x86: bool,
}

/// Takes `n` bytes from the start of `s`.
#[inline(always)]
fn take<'a>(s: &mut &'a [u8], n: usize) -> Result<&'a [u8], Error> {
    let (a, b) = s.split_at_checked(n).ok_or(Error::Corrupt)?;
    *s = b;
    Ok(a)
}

/// What is written so far, and room for the rest.
struct Out<'a> {
    buf: &'a mut [u8],
    at: usize,
}

/// How many bytes are copied at once.
const STEP: usize = 16;

/// Copies `n` bytes, and up to [`STEP`] after them.
///
/// # Safety
/// There must be `n` rounded up to the next multiple of `STEP` bytes, and at least `STEP`, to
/// read at `from` and to write at `to`. The two may overlap only behind the `n` bytes.
#[inline(always)]
unsafe fn copy_over(from: *const u8, to: *mut u8, n: usize) {
    let mut i = 0;
    loop {
        // SAFETY: as the caller says.
        unsafe {
            let x = from.add(i).cast::<[u8; STEP]>().read();
            to.add(i).cast::<[u8; STEP]>().write(x);
        }
        i += STEP;
        if i >= n {
            break;
        }
    }
}

impl Out<'_> {
    /// Appends `n` bytes, which `fill` puts there.
    #[inline(always)]
    fn put(&mut self, n: usize, fill: impl FnOnce(&mut [u8])) -> Result<(), Error> {
        let to = self.buf.get_mut(self.at..).and_then(|b| b.get_mut(..n));
        fill(to.ok_or(Error::Corrupt)?);
        self.at += n;
        Ok(())
    }

    /// Appends `n` bytes of `s` from `from` on.
    #[inline(always)]
    fn add(&mut self, s: &[u8], from: usize, n: usize) -> Result<(), Error> {
        if from + n + STEP <= s.len() && self.at + n + STEP <= self.buf.len() {
            // SAFETY: that many bytes are left in both.
            unsafe { copy_over(s.as_ptr().add(from), self.buf.as_mut_ptr().add(self.at), n) };
            self.at += n;
            return Ok(());
        }
        let x = s.get(from..from + n).ok_or(Error::Corrupt)?;
        self.put(n, |to| to.copy_from_slice(x))
    }

    /// Appends what is at `v`, which has been written before.
    #[inline(always)]
    fn again(&mut self, v: Span) -> Result<(), Error> {
        let (from, n) = (v.at(), v.len());
        debug_assert!(from + n <= self.at);
        if self.at + n + STEP <= self.buf.len() {
            let p = self.buf.as_mut_ptr();
            // SAFETY: that many bytes are left at `at`, and more at `from`, as that is
            // not behind it.
            unsafe { copy_over(p.add(from), p.add(self.at), n) };
        } else if self.at + n <= self.buf.len() {
            self.buf.copy_within(from..from + n, self.at);
        } else {
            return Err(Error::Corrupt);
        }
        self.at += n;
        Ok(())
    }
}

/// The digits of `n`, which are at least `least`, at the end of the first [`DIGITS`] bytes, and
/// how many they are.
#[inline(always)]
fn digits(n: i64, least: usize) -> ([u8; DIGITS + STEP], usize) {
    let (mut left, mut from) = (n as u64, DIGITS);
    let mut to = [b'0'; DIGITS + STEP];
    while left > 0 {
        from -= 1;
        to[from] = b'0' + (left % 10) as u8;
        left /= 10;
    }
    (to, DIGITS - from.min(DIGITS - least))
}

/// Writes four bits a digit, and hyphens between them if it is a UUID.
#[inline(always)]
fn unpack(mut s: &[u8], to: &mut [u8], uuid: bool) {
    let mut put = |to: &mut [u8]| {
        let (now, rest) = s.split_at(to.len() / 2);
        s = rest;
        for (d, b) in to.as_chunks_mut::<2>().0.iter_mut().zip(now) {
            *d = [b >> 4, b & 15].map(|n| HEX_DIGITS[n as usize]);
        }
    };
    if uuid {
        to.fill(b'-');
        for part in [0..8, 9..13, 14..18, 19..23, 24..36] {
            put(&mut to[part]);
        }
    } else {
        put(to);
    }
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

impl Join {
    pub(crate) fn new() -> Self {
        Join {
            model: Model::default(),
            args: Vec::new(),
            parts: Vec::new(),
            streams: Default::default(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Fills `out` with what `self.streams` were made from.
    pub(crate) fn join(&mut self, out: &mut [u8]) -> Result<(), Error> {
        if out.len() > 1 << MAX_LOG {
            return Err(Error::Corrupt);
        }
        self.read_templates(out.len())?;
        self.read_args()?;
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.lines_x86(out) },
            _ => self.lines(out),
        }
    }

    /// Finds the slots and the parts of the templates, for `n` bytes.
    fn read_templates(&mut self, n: usize) -> Result<(), Error> {
        let m = &mut self.model;
        m.start();
        self.parts.clear();
        let most_slots = n / PER_SLOT;
        let text = &self.streams[TEXTS][..];
        let (total, lines) = (self.streams[CODES].len(), self.streams[NEXT].len() as u64);
        if total > n / PER_VARIABLE || text.last().is_some_and(|&c| c != b'\n') {
            return Err(Error::Corrupt);
        }
        let mut times = &self.streams[TIMES][..];
        let (mut code, mut from, mut each) = (0u64, 0, None);
        for (i, &c) in text.iter().enumerate() {
            if c != HOLE && c != b'\n' {
                continue;
            }
            self.parts.push((from as u32, (i - from) as u32));
            from = i + 1;
            let n = match each {
                Some(n) => n,
                None => {
                    let (n, k) = varint::get(times).ok_or(Error::Corrupt)?;
                    times = &times[k..];
                    if n == 0 || n > lines {
                        return Err(Error::Corrupt);
                    }
                    n
                }
            };
            each = Some(n);
            if c == HOLE {
                if m.slots.len() == most_slots {
                    return Err(Error::Corrupt);
                }
                let slot = Slot {
                    code: code as u32,
                    ..Slot::NEW
                };
                m.slots.push(slot);
                code += n;
                if code > total as u64 {
                    return Err(Error::Corrupt);
                }
            } else {
                if m.first.len() > MAX_TEMPLATES {
                    return Err(Error::Corrupt);
                }
                m.first.push(m.slots.len() as u32);
                each = None;
            }
        }
        if code != total as u64 || !times.is_empty() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Finds what belongs to each code, and where that is for each slot.
    fn read_args(&mut self) -> Result<(), Error> {
        let st = &self.streams;
        let slots = &mut self.model.slots;
        self.args.clear();
        let mut planes: [&[u8]; 8] = std::array::from_fn(|q| &st[PLANES + q][..]);
        let (mut numbers, mut lengths) = (&st[NUMBERS][..], &st[LENGTHS][..]);
        let (mut known, mut known_high) = (&st[KNOWN][..], &st[KNOWN_HIGH][..]);
        let (mut word, mut byte) = (0, 0);
        for i in 0..slots.len() {
            slots[i].arg = self.args.len() as u32;
            let to = slots
                .get(i + 1)
                .map_or(st[CODES].len(), |s| s.code as usize);
            for &code in &st[CODES][slots[i].code as usize..to] {
                let arg = match code {
                    AFTER | SAME => continue,
                    NUMBER | SHORT_NUMBER => {
                        let b = take(&mut numbers, 1)?[0] as u64;
                        if b < FAR {
                            b
                        } else {
                            let mut v = 0;
                            // One byte more for each from `FAR` on, and up to eight.
                            let n = (b - FAR) as usize + 1;
                            for (q, p) in planes
                                .get_mut(..n)
                                .ok_or(Error::Corrupt)?
                                .iter_mut()
                                .enumerate()
                            {
                                v |= (take(p, 1)?[0] as u64) << (8 * q);
                            }
                            v
                        }
                    }
                    KNOWN_WORD => {
                        let low = take(&mut known, 2)?;
                        let high = take(&mut known_high, 1)?[0];
                        u32::from_le_bytes([low[0], low[1], high, 0]) as u64
                    }
                    WORD => {
                        let s = &st[WORDS][word..];
                        let s = &s[..s.len().min(MOST + 1)];
                        let n = s.iter().position(|&c| c == b'\n').ok_or(Error::Corrupt)?;
                        word += n + 1;
                        Span::new(word - n - 1, n).0 as u64
                    }
                    UUID => {
                        byte += 16;
                        Span::new(byte - 16, 36).0 as u64
                    }
                    HEX => {
                        let n = take(&mut lengths, 1)?[0] as usize;
                        if n > MOST || !n.is_multiple_of(2) {
                            return Err(Error::Corrupt);
                        }
                        byte += n / 2;
                        Span::new(byte - n / 2, n).0 as u64
                    }
                    _ => return Err(Error::Corrupt),
                };
                self.args.push(arg);
            }
        }
        let left = planes
            .iter()
            .chain([&numbers, &lengths, &known, &known_high]);
        if left.into_iter().any(|s| !s.is_empty())
            || word != st[WORDS].len()
            || byte != st[BYTES].len()
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// [`lines`](Self::lines) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2, LZCNT and POPCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    unsafe fn lines_x86(&mut self, out: &mut [u8]) -> Result<(), Error> {
        self.lines(out)
    }

    #[inline(always)]
    fn lines(&mut self, out: &mut [u8]) -> Result<(), Error> {
        let (m, st) = (&mut self.model, &self.streams);
        let mut ids = &st[IDS][..];
        let mut out = Out { buf: out, at: 0 };
        let mut new = 0;
        for (i, &how) in st[NEXT].iter().enumerate() {
            if i > 0 {
                out.put(1, |to| to[0] = b'\n')?;
            }
            let next = m.next();
            let id = match how {
                AFTER_TWO => m.two[next[0]],
                AFTER_ONE => m.one[next[1]],
                BY_ID => {
                    let b = take(&mut ids, 2)?;
                    u16::from_le_bytes([b[0], b[1]]) as u32
                }
                NEW => {
                    new += 1;
                    new - 1
                }
                _ => return Err(Error::Corrupt),
            };
            m.take(next, id);
            let id = id as usize;
            let &[from, to] = m
                .first
                .get(id..)
                .and_then(|f| f.first_chunk())
                .ok_or(Error::Corrupt)?;
            // Each template has one part more than it has slots.
            let parts = &self.parts[from as usize + id..][..(to - from) as usize + 1];
            let (&(last, last_len), parts) = parts.split_last().ok_or(Error::Corrupt)?;
            let mut before = [0; 2];
            for (place, &(at, n)) in parts.iter().enumerate() {
                out.add(&st[TEXTS], at as usize, n as usize)?;
                let i = from as usize + place;
                variable(m, st, &self.args, &mut out, i, place, &mut before)?;
            }
            out.add(&st[TEXTS], last as usize, last_len as usize)?;
        }
        match out.at == out.buf.len() && ids.is_empty() {
            true => Ok(()),
            false => Err(Error::Corrupt),
        }
    }
}

/// Writes the next variable of slot `i`, which has the two in `before` before it in the line.
#[inline(always)]
fn variable(
    m: &mut Model,
    st: &[Vec<u8>; STREAMS],
    args: &[u64],
    out: &mut Out<'_>,
    i: usize,
    place: usize,
    before: &mut [u32; 2],
) -> Result<(), Error> {
    let slot = m.slots[i];
    let code = *st[CODES].get(slot.code as usize).ok_or(Error::Corrupt)?;
    m.slots[i].code += 1;
    let from = out.at;
    if code == SAME {
        out.again(slot.last)?;
        m.note(place, slot.number, slot.last.len());
        m.slots[i].last = Span::new(from, slot.last.len());
        *before = [slot.hash, before[0]];
        return Ok(());
    }
    let key = Model::key(i, *before);
    let mut n = -1;
    if code == AFTER {
        out.again(m.after[key])?;
    } else {
        let arg = *args.get(slot.arg as usize).ok_or(Error::Corrupt)?;
        m.slots[i].arg += 1;
        match code {
            NUMBER | SHORT_NUMBER => {
                if slot.number < 0 {
                    return Err(Error::Corrupt);
                }
                let (g, pick) = m.guesses(&slot, place);
                n = g[pick].wrapping_add((arg >> 1) as i64 ^ -((arg & 1) as i64));
                if n < 0 {
                    return Err(Error::Corrupt);
                }
                learn(&mut m.slots[i].off, g, n);
                let least = match code {
                    NUMBER => slot.last.len(),
                    _ => 1,
                };
                let (digits, len) = digits(n, least);
                out.add(&digits, DIGITS - len, len)?;
            }
            KNOWN_WORD => out.again(*m.words.get(arg as usize).ok_or(Error::Corrupt)?)?,
            _ => {
                let v = Span(arg as u32);
                let n = v.len();
                match code {
                    WORD => out.add(&st[WORDS], v.at(), n)?,
                    _ => out.put(n, |to| unpack(&st[BYTES][v.at()..], to, code == UUID))?,
                }
                m.words.push(Span::new(from, n));
            }
        }
    }
    let v = Span::new(from, out.at - from);
    let x = v.of(out.buf);
    if n < 0 {
        n = number(x);
    }
    let h = hash(x);
    m.note(place, n, x.len());
    m.after[key] = v;
    let slot = &mut m.slots[i];
    (slot.last, slot.hash, slot.number) = (v, h, n);
    *before = [h, before[0]];
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testrng::Rng;

    /// Lines as a service may write them, with something of every kind.
    pub(crate) fn log(seed: u64, n: usize) -> Vec<u8> {
        let mut r = Rng::new(seed);
        let mut s = String::new();
        let (mut time, mut id) = (1_700_000_000_123_456_789u64, 95u64);
        let hex = |r: &mut Rng, n: usize| -> String {
            (0..n)
                .map(|_| HEX_DIGITS[r.below(16) as usize] as char)
                .collect()
        };
        let users: Vec<String> = (0..20)
            .map(|i| format!("user{}-{i}", hex(&mut r, 5)))
            .collect();
        while s.len() < n {
            time += r.below(1 << 24) as u64;
            id += r.below(3) as u64;
            let user = &users[r.below(20) as usize];
            let (ms, rest) = (time / 1_000_000 % 1000, time % 1000);
            s += &match r.below(8) {
                0..4 => format!(
                    "12:{:02}.{ms:03} INFO request {id} by {user} took {rest}us\n",
                    id % 60
                ),
                4 => format!(
                    "{time} {{\"trace\":\"{}\",\"n\":{}}}\r\n",
                    hex(&mut r, 32),
                    rest % 12
                ),
                5 => {
                    let h = [8, 4, 4, 4, 12].map(|n| hex(&mut r, n)).join("-");
                    format!("WARN pod {h} of {user} restarted {} times\n", id / 9)
                }
                6 => format!(
                    "x{}y 10.0.{}.{} \x01 café {id:09}\n",
                    id % 7,
                    rest % 4,
                    rest % 256
                ),
                _ => "retrying\n\n".to_string(),
            };
        }
        s.into_bytes()
    }

    /// Both CPU variants must split alike and give the text back.
    fn check(s: &[u8]) -> bool {
        let (mut a, mut b) = (Split::new(), Split::new().plain());
        let done = a.split(s);
        assert_eq!(done, b.split(s));
        if !done {
            return false;
        }
        assert!(a.streams == b.streams);
        for mut j in [Join::new(), Join::new().plain()] {
            j.streams.clone_from(&a.streams);
            let mut out = vec![0xAA; s.len()];
            j.join(&mut out).unwrap();
            assert!(out == s);
            // What is left over or missing must be noticed.
            let wrong = [s.len() - 1, s.len() + 1];
            assert!(wrong.iter().all(|&n| j.join(&mut vec![0; n]).is_err()));
        }
        true
    }

    #[test]
    fn logs_come_back() {
        for (seed, n) in [(1, 20_000), (2, 300_000), (3, 2_000_000)] {
            let s = log(seed, n);
            assert!(check(&s), "{n}");
            assert!(check(&s[..n - 1]), "{n}");
        }
    }

    #[test]
    fn odd_lines_come_back() {
        let base = log(4, 200_000);
        let long = [
            &[b'7'; 300][..],
            &[b'a'; 126],
            b"1",
            &[b'z'; 200],
            b"2",
            &[200; 130],
        ]
        .concat();
        let odd: &[&[u8]] = &[
            b"",
            b"\n",
            b"\n\n\n",
            b"0",
            b"\x01\x01 \x01",
            b"9223372036854775807 9223372036854775808 9999999999999999999 10000000000000000000",
            b"9223372036854775807 0 9223372036854775807 0",
            b"5 05 005 5 50 050 7 00 0",
            b"5ms 12us 7xyz 8x9 1s\x01 \x01s -1 1- _2 --",
            b"no newline 1",
            &[b'5'; 64],
            &[0xFF; 65],
            &long,
        ];
        for o in odd {
            // Alone they hardly ever pay, but must not do any harm.
            check(o);
            for times in [1, 3] {
                let more = [o, &b"\n"[..]].concat().repeat(times);
                assert!(check(&[&more[..], &base].concat()));
                assert!(check(&[&base[..], &more].concat()));
                assert!(check(&[&base[..], o].concat()));
            }
        }
        let mut r = Rng::new(5);
        for round in 0..30 {
            let mut s = base.clone();
            for _ in 0..1 << (round % 10) {
                let i = r.below(s.len() as u32) as usize;
                s[i] = match r.below(3) {
                    0 => b"\n\x01\r -0"[r.below(6) as usize],
                    1 => b'0' + r.below(10) as u8,
                    _ => r.below(256) as u8,
                };
            }
            check(&s);
        }
    }

    #[test]
    fn other_data_is_left_alone() {
        let mut r = Rng::new(6);
        let noise: Vec<u8> = (0..4_000_000).map(|_| r.below(256) as u8).collect();
        assert!(!check(&noise));
        let digits: Vec<u8> = noise
            .iter()
            .map(|b| b"0123456789 \n"[*b as usize % 12])
            .collect();
        assert!(!check(&digits));
        // A new template on every line, and more variables than can be.
        let words: Vec<u8> = noise
            .iter()
            .map(|b| b"abcdefgh \n"[*b as usize % 10])
            .collect();
        assert!(!check(&words));
        assert!(!check(&b"1 ".repeat(1 << 20)));
        assert!(!check(&vec![b'\n'; 1 << 20]));
    }

    #[test]
    fn damaged_streams_do_no_harm() {
        let s = log(7, 60_000);
        let mut a = Split::new();
        assert!(a.split(&s));
        let mut r = Rng::new(8);
        let mut j = Join::new();
        let mut out = vec![0; s.len()];
        for round in 0..3000 {
            j.streams.clone_from(&a.streams);
            for _ in 0..1 + round % 3 {
                let t = &mut j.streams[r.below(STREAMS as u32) as usize];
                let at = r.below(t.len() as u32 + 1) as usize;
                match r.below(4) {
                    0 => t.truncate(at),
                    1 => t.insert(at, r.below(256) as u8),
                    _ if at == t.len() => t.clear(),
                    2 => t[at] = r.below(8) as u8,
                    _ => t[at] ^= 1 << r.below(8),
                }
            }
            let _ = j.join(&mut out);
        }
        // And it still works after that.
        j.streams.clone_from(&a.streams);
        j.join(&mut out).unwrap();
        assert!(out == s);
    }
}
