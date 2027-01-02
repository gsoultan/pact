//! Codes that both sides learn from what went before, for blocks that follow
//! each other. They cost nothing to send, which is what a short block needs, and
//! soon fit better than any code made in advance could.
//!
//! There is one code for each of the [`KINDS`] of symbols in a chunk. They start
//! out as the fixed codes for blocks after the dictionary. What a block
//! teaches is put to use once it is over: both sides count its symbols, and when
//! a kind has many new ones, its code is made again from all counts.

use crate::fixed::{FIXED_AFTER, Fixed};
use crate::huff::{self, LUT_SIZE, MAX_LEN};

/// Literals have a code for each class of byte that may be before them.
pub(crate) const CLASSES: usize = 4;
pub(crate) const COMMANDS: usize = CLASSES;
/// Length bytes of literals.
pub(crate) const RUNS: usize = CLASSES + 1;
/// Length bytes of matches.
pub(crate) const LENGTHS: usize = CLASSES + 2;
/// Offset symbols.
pub(crate) const OFFSETS: usize = CLASSES + 3;
pub(crate) const KINDS: usize = CLASSES + 4;

/// What a new symbol counts.
const NEW: u32 = 2;
/// Once a code is made, its counts are halved if they add up to more than this, so
/// that old ones count for less.
const LIMIT: u32 = 1 << 14;
/// A code is made again when this part of its counts are new.
const PART: u32 = 4;

/// The class of each byte.
pub(crate) static CLASS: [u8; 256] = {
    let mut t = [3; 256];
    let mut b = 0;
    while b < 256 {
        t[b] = match b as u8 {
            b'a'..=b'z' => 0,
            b'0'..=b'9' | b'A'..=b'Z' => 1,
            b' ' | b'\n' | b'\t' => 2,
            _ => 3,
        };
        b += 1;
    }
    t
};
/// The class that counts at the start of a stream.
pub(crate) const FIRST_CLASS: usize = 3;

/// The fixed code that each kind starts with.
fn first(kind: usize) -> &'static Fixed {
    &FIXED_AFTER[match kind {
        ..CLASSES => 0,
        COMMANDS => 1,
        RUNS | LENGTHS => 2,
        _ => 3,
    }]
}

/// What was seen of each kind.
struct Counts {
    seen: [[u32; 256]; KINDS],
    total: [u32; KINDS],
    /// How much of that is newer than the code.
    since: [u32; KINDS],
}

impl Counts {
    fn new() -> Self {
        let mut c = Counts {
            seen: [[0; 256]; KINDS],
            total: [0; KINDS],
            since: [0; KINDS],
        };
        c.reset();
        c
    }

    fn reset(&mut self) {
        self.since = [0; KINDS];
        for (k, (seen, total)) in self.seen.iter_mut().zip(&mut self.total).enumerate() {
            // The counts that such a code would be made from, but none for
            // the longest: most of those symbols do not occur.
            *seen = first(k).lens.map(|l| (1 << MAX_LEN >> l) & !1);
            *total = seen.iter().sum();
        }
    }

    /// Ends the block, which has taught `new` of each kind. Kinds that need a new
    /// code get one: `make` is given the kind and the code.
    #[inline(always)]
    fn commit(&mut self, new: &mut [u32; KINDS], mut make: impl FnMut(usize, &huff::Sorted)) {
        for (k, new) in new.iter_mut().enumerate() {
            let n = std::mem::take(new) * NEW;
            self.total[k] += n;
            self.since[k] += n;
            if self.since[k] <= self.total[k] / PART {
                continue;
            }
            self.since[k] = 0;
            let seen = &mut self.seen[k];
            let total = &mut self.total[k];
            let mut halve = |seen: &mut [u32; 256], most: u32| {
                while *total > most {
                    for s in &mut *seen {
                        *s /= 2;
                    }
                    *total = seen.iter().sum();
                }
            };
            // So no two of them are too large for `Sorted`.
            halve(seen, 2 * LIMIT - 1);
            // Every symbol has a code, whether it was seen or not.
            let counts = seen.map(|c| 4 * c + 1);
            make(k, &huff::Sorted::new(&counts));
            halve(seen, LIMIT);
        }
    }
}

type Table = [[u32; 256]; KINDS];

#[inline(always)]
fn add(to: &mut Table, kind: usize, syms: &[u8], n: u32) {
    let to = &mut to[kind];
    for &s in syms {
        to[s as usize] += n;
    }
}

/// Adds literals by their class. Returns how many there are of each.
#[inline(always)]
fn add_literals(to: &mut Table, lits: &[u8], n: u32) -> [u32; CLASSES] {
    let to = to.first_chunk_mut::<CLASSES>().unwrap();
    let mut counts = [0; CLASSES];
    let mut class = FIRST_CLASS;
    for part in lits.chunks(1 << 15) {
        // All four in one register: as a rule the next is of the same class.
        let mut four = 0u64;
        for &b in part {
            to[class & (CLASSES - 1)][b as usize] += n;
            four += 1 << (16 * class as u32);
            class = CLASS[b as usize] as usize;
        }
        for (k, c) in counts.iter_mut().enumerate() {
            *c += (four >> (16 * k)) as u32 & 0xFFFF;
        }
    }
    counts
}

/// The codes as the encoder needs them.
pub(crate) struct Encoder {
    counts: Counts,
    /// See `huff::Encoder::codes`.
    codes: [[u64; 256]; KINDS],
    /// What the block that is not over has, which may not count in the end, and how
    /// many of each kind.
    more: Table,
    new: [u32; KINDS],
}

/// And as the decoder does.
pub(crate) struct Decoder {
    counts: Counts,
    /// See `huff::Decoder::x1`. Entries for literals have the class of the next one
    /// in bits 6 and 7.
    tables: [[u16; LUT_SIZE]; KINDS],
    /// How many symbols of each kind the block that is not over has.
    new: [u32; KINDS],
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            counts: Counts::new(),
            codes: std::array::from_fn(|k| first(k).codes),
            more: [[0; 256]; KINDS],
            new: [0; KINDS],
        }
    }

    /// Goes back to the start.
    pub(crate) fn reset(&mut self) {
        self.forget();
        self.counts.reset();
        self.codes = std::array::from_fn(|k| first(k).codes);
    }

    pub(crate) fn code(&self, kind: usize) -> &[u64; 256] {
        &self.codes[kind]
    }

    pub(crate) fn literals(&self) -> &[[u64; 256]; CLASSES] {
        self.codes.first_chunk().unwrap()
    }

    /// Leaves out the block that is not over.
    pub(crate) fn forget(&mut self) {
        for (more, n) in self.more.iter_mut().zip(&mut self.new) {
            if *n > 0 {
                more.fill(0);
                *n = 0;
            }
        }
    }

    #[inline(always)]
    pub(crate) fn add(&mut self, kind: usize, syms: &[u8]) {
        add(&mut self.more, kind, syms, NEW);
        self.new[kind] += syms.len() as u32;
    }

    #[inline(always)]
    pub(crate) fn add_literals(&mut self, lits: &[u8]) {
        for (k, n) in add_literals(&mut self.more, lits, NEW).iter().enumerate() {
            self.new[k] += n;
        }
    }

    pub(crate) fn commit(&mut self) {
        for (k, &n) in self.new.iter().enumerate() {
            if n > 0 {
                let more = &mut self.more[k];
                for (s, m) in self.counts.seen[k].iter_mut().zip(more) {
                    *s += std::mem::take(m);
                }
            }
        }
        let codes = &mut self.codes;
        self.counts
            .commit(&mut self.new, |k, code| code.codes(&mut codes[k]));
    }
}

impl Decoder {
    pub(crate) fn new() -> Box<Self> {
        let mut d = Box::new(Decoder {
            counts: Counts::new(),
            tables: [[0; LUT_SIZE]; KINDS],
            new: [0; KINDS],
        });
        d.fill_all();
        d
    }

    fn fill_all(&mut self) {
        for (k, table) in self.tables.iter_mut().enumerate() {
            fill(k, &huff::Sorted::from_lengths(&first(k).lens), table);
        }
    }

    pub(crate) fn reset(&mut self) {
        self.new = [0; KINDS];
        self.counts.reset();
        self.fill_all();
    }

    pub(crate) fn table(&self, kind: usize) -> &[u16; LUT_SIZE] {
        &self.tables[kind]
    }

    /// The tables of all classes, one after the other.
    pub(crate) fn literals(&self) -> &[u16] {
        self.tables[..CLASSES].as_flattened()
    }

    #[inline(always)]
    pub(crate) fn add(&mut self, kind: usize, syms: &[u8]) {
        add(&mut self.counts.seen, kind, syms, NEW);
        self.new[kind] += syms.len() as u32;
    }

    #[inline(always)]
    pub(crate) fn add_literals(&mut self, lits: &[u8]) {
        for (k, n) in add_literals(&mut self.counts.seen, lits, NEW)
            .iter()
            .enumerate()
        {
            self.new[k] += n;
        }
    }

    #[inline(always)]
    pub(crate) fn commit(&mut self) {
        let tables = &mut self.tables;
        self.counts
            .commit(&mut self.new, |k, code| fill(k, code, &mut tables[k]));
    }
}

#[inline(always)]
fn fill(kind: usize, code: &huff::Sorted, table: &mut [u16; LUT_SIZE]) {
    let mark = |s: usize| (CLASS[s] as u16) << 6;
    code.fill(table, |s| if kind < CLASSES { mark(s) } else { 0 });
}
