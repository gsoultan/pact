//! A reversible filter that makes programs easier to compress.
//!
//! A call says how far away its target is, so two calls of one function have
//! different bytes, and so do two loads of one constant. The four bytes of
//! such an operand also cut in two what would be one match in the code around
//! them. The filter turns distances into addresses and takes all 32-bit
//! operands out of the code, each kind into a stream of its own. For this it
//! has to know the length of every instruction. The bytes that stay behind
//! are enough to tell, so the decoder can put everything back. ARM64 code is
//! simpler, and only gets its addresses.
//!
//! Next to the code are tables of addresses that grow from one record to the
//! next. There the filter stores the differences.
//!
//! # What is stored
//!
//! A filtered block is a few streams, one after the other. The last one has the
//! bytes that stay and the others the operands:
//!
//! | stream | unit    | what it holds                                       |
//! |--------|---------|-----------------------------------------------------|
//! | wides  | 8 bytes | 64-bit immediates                                   |
//! | imms   | 4 bytes | 32-bit immediates                                   |
//! | disps  | 4 bytes | 32-bit displacements from a register                |
//! | addrs  | 4 bytes | addresses of data                                   |
//! | calls  | 4 bytes | targets of calls                                    |
//! | fars   | 4 bytes | targets of jumps that are far from the one before   |
//! | jumps  | 2 bytes | jumps                                               |
//! | main   | 1 byte  | all other bytes of the block, in order              |
//!
//! Side information in front of the coded block says how long the streams are
//! and where the code and the tables are. `docs/format.md` has the layout of
//! that, and all rules: for the lengths of instructions, for addresses, and for
//! each kind of table.

use crate::{Error, varint};

/// Runs start at multiples of this and end at one or at the end of the block.
const UNIT: usize = 1 << 12;
/// Parsing stops when a run has fewer bytes than this left, so that the short
/// copies that move an instruction never leave the run.
const TAIL: usize = 32;
/// Main bytes, or raw ones for the encoder, that the fast paths parse ahead.
const AHEAD: usize = 1 << 10;
/// Bytes past the end of a buffer that may be read or written. Parsing
/// ahead takes at most four bytes from a stream for each main byte.
const SLACK: usize = 4 * AHEAD + 128;

/// The layout of an instruction, packed in a word whose fields add up: the
/// layout of an instruction is the sum of the layouts of its parts.
type Layout = u32;

/// Bits 0 to 4: all bytes of the instruction.
const RAW: Layout = 1;
/// Bits 8 to 11: the bytes in front of the displacement.
const HEAD: Layout = 1 << 8;
/// Bits 12 to 15: the bytes that stay in the main stream.
const MAIN: Layout = 1 << 12;
/// Bits 16 to 18: which displacement leaves it, if any.
const DISP: Layout = 1 << 16;
/// Bits 20 and 21: which immediate leaves it, if any.
const IMM: Layout = 1 << 20;
/// A ModRM byte follows the opcode.
const MODRM: Layout = 1 << 24;
/// The opcode alone does not tell the layout.
const ODD: Layout = 1 << 25;

/// `n` bytes of prefixes, opcode, ModRM and SIB.
const fn head(n: u32) -> Layout {
    n * (RAW + HEAD + MAIN)
}
const RM: Layout = MODRM + head(1);
/// A byte after those: a short displacement or immediate.
const BYTE: Layout = RAW + MAIN;
const IMM32: Layout = 4 * RAW + IMM;
/// A 64-bit immediate.
const IMM64: Layout = 2 * IMM32;
const fn disp(kind: usize) -> Layout {
    4 * RAW + kind as u32 * DISP
}

/// Kinds of operand that leave the main stream. An immediate may come after
/// one of the two before it.
const NONE: usize = 0;
const CALL: usize = 1;
const DISP32: usize = 2;
const ADDR: usize = 3;
const IMMED: usize = 4;
const JUMP: usize = 5;
/// Not a kind, but where the decoder keeps the cursors of two more streams.
const WIDE: usize = 6;
const REST: usize = 7;

/// Layouts by opcode, for 32-bit and 64-bit code.
static ONE: [[Layout; 256]; 2] = [one(false), one(true)];
/// Layouts by the byte after 0F.
static TWO: [Layout; 256] = two();
/// What a ModRM byte adds to the opcode's layout.
static RMS: [Layout; 256] = rms();

const fn one(long: bool) -> [Layout; 256] {
    let mut t = [head(1); 256];
    let mut i = 0;
    while i < 256 {
        let op = i as u8;
        t[i] += match op {
            0x0F | 0x66 | 0x62 | 0xC4 | 0xC5 | 0xF6 | 0xF7 => ODD,
            0x00..=0x3F if op & 7 < 4 => RM,
            0x00..=0x3F if op & 7 == 4 => BYTE,
            0x00..=0x3F if op & 7 == 5 => IMM32,
            0x63 | 0x84..=0x8F | 0xD0..=0xD3 | 0xD8..=0xDF | 0xFE | 0xFF => RM,
            0x68 | 0xA9 | 0xB8..=0xBF => IMM32,
            0x69 | 0x81 | 0xC7 => RM + IMM32,
            0x6A | 0x70..=0x7F | 0xA8 | 0xB0..=0xB7 | 0xCD | 0xE0..=0xE7 | 0xEB => BYTE,
            0x6B | 0x80 | 0x83 | 0xC0 | 0xC1 | 0xC6 => RM + BYTE,
            0xC2 | 0xCA => 2 * BYTE,
            0xC8 => 3 * BYTE,
            0xE8 => disp(CALL),
            0xE9 => disp(JUMP),
            0xA0..=0xA3 if long => 8 * BYTE,
            0xA0..=0xA3 => disp(ADDR),
            0x82 if !long => RM + BYTE,
            0x9A | 0xEA if !long => 6 * BYTE,
            0xD4 | 0xD5 if !long => BYTE,
            _ => 0,
        };
        i += 1;
    }
    t
}

const fn two() -> [Layout; 256] {
    let mut t = [head(2); 256];
    let mut i = 0;
    while i < 256 {
        t[i] += match i as u8 {
            0x38 | 0x3A => ODD,
            0x04..=0x0C | 0x0E | 0x24..=0x27 | 0x30..=0x3F | 0x77 => 0,
            0xA0..=0xA2 | 0xA8..=0xAA | 0xC8..=0xCF => 0,
            0x0F | 0x70..=0x73 | 0xA4 | 0xAC | 0xBA | 0xC2 | 0xC4..=0xC6 => RM + BYTE,
            0x80..=0x8F => disp(JUMP),
            _ => RM,
        };
        i += 1;
    }
    t
}

const fn rms() -> [Layout; 256] {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        let (mode, rm) = (i >> 6, i & 7);
        t[i] = match (mode, rm) {
            (3, _) => 0,
            (0, 5) => disp(ADDR),
            _ => {
                let sib = if rm == 4 { head(1) } else { 0 };
                sib + [0, BYTE, disp(DISP32)][mode]
            }
        };
        i += 1;
    }
    t
}

/// What the ModRM byte at the front of `w`, and the SIB byte after it, add.
#[inline(always)]
fn modrm(w: u64) -> Layout {
    // An index without a base register has a 32-bit displacement.
    let far = w & 0x07C7 == 0x0504;
    RMS[w as u8 as usize] + far as u32 * disp(DISP32)
}

/// The layout of the instruction that starts with the bytes of `w`.
#[inline(always)]
pub(crate) fn layout(w: u64, long: bool) -> Layout {
    let rex = long && w & 0xF0 == 0x40;
    let at = w >> (8 * rex as u32);
    let s = ONE[long as usize][at as u8 as usize] + rex as u32 * head(1);
    let mov64 = rex && w & 0xF808 == 0xB808;
    if s & ODD != 0 || mov64 {
        return odd_layout(w, long);
    }
    if s & MODRM != 0 {
        return s + modrm(at >> 8);
    }
    s
}

/// [`layout`] for the opcodes that need a closer look.
fn odd_layout(w: u64, long: bool) -> Layout {
    let rex = long && w & 0xF0 == 0x40;
    let mov64 = rex && w & 0xF808 == 0xB808;
    let w = w >> (8 * rex as u32);
    let s = head(1 + rex as u32);
    let next = (w >> 8) as u8;
    // The opcode after a VEX or EVEX prefix, and what follows.
    let vex = |map: u8, w: u64| match (map, w as u8) {
        (1, 0x77) => head(1),
        (1, 0x70..=0x73 | 0xC2 | 0xC4..=0xC6) | (3, _) => head(1) + RM + BYTE + modrm(w >> 8),
        (1 | 2 | 5 | 6, _) => head(1) + RM + modrm(w >> 8),
        _ => 0,
    };
    let new = long || next >= 0xC0;
    match w as u8 {
        _ if mov64 => s + IMM64,
        0x0F => match next {
            0x38 => s + head(2) + RM + modrm(w >> 24),
            0x3A => s + head(2) + RM + BYTE + modrm(w >> 24),
            _ => {
                let t = TWO[next as usize] - head(1);
                s + t + if t & MODRM != 0 { modrm(w >> 16) } else { 0 }
            }
        },
        0xF6 if next & 0x30 == 0 => s + RM + BYTE + modrm(w >> 8),
        0xF7 if next & 0x30 == 0 => s + RM + IMM32 + modrm(w >> 8),
        0xF6 | 0xF7 => s + RM + modrm(w >> 8),
        0x66 if !rex => {
            // It turns the 32-bit immediate of an opcode right after it into
            // one of 16 bits, which stays. Otherwise it stands alone.
            let t = match next {
                0xF7 if w & 0x30_0000 == 0 => head(1) + RM + IMM32,
                op => ONE[long as usize][op as usize],
            };
            if t & (3 * IMM) == 0 {
                return s;
            }
            let rm = if t & MODRM != 0 { modrm(w >> 16) } else { 0 };
            s + t + rm - IMM32 + 2 * BYTE
        }
        0x62 if new => s + head(3) + vex(next & 7, w >> 32),
        0xC5 if new => s + head(1) + vex(1, w >> 16),
        0xC4 if new => s + head(2) + vex(next & 31, w >> 24),
        0x62 | 0xC4 | 0xC5 => s + RM + modrm(w >> 8),
        _ => s,
    }
}

/// A layout taken apart.
struct Parts {
    raw: usize,
    head: usize,
    main: usize,
    disp: usize,
    imm: u32,
}

impl Parts {
    #[inline(always)]
    fn new(s: Layout) -> Self {
        Parts {
            raw: (s & 31) as usize,
            head: (s >> 8 & 15) as usize,
            main: (s >> 12 & 15) as usize,
            disp: (s >> 16 & 7) as usize,
            imm: s >> 20 & 3,
        }
    }
}

/// The streams of a filtered block before the main one, in order.
const WIDES: usize = 0;
const IMMS: usize = 1;
const DISPS: usize = 2;
const ADDRS: usize = 3;
const CALLS: usize = 4;
const FARS: usize = 5;
const JUMPS: usize = 6;
const STREAMS: usize = 7;
/// Bytes in a unit of each.
const UNITS: [usize; STREAMS] = [8, 4, 4, 4, 4, 4, 2];

/// A jump unit below [`FAR`] is how far the target is from the last one, plus
/// this.
const NEAR: u32 = 0x7F80;
/// Units from here on say that the target is in the `fars` stream; the lowest
/// bit is set if the next jump counts from there.
const FAR: u32 = 0xFF00;

/// Whether a jump's target is close enough for the next one to be measured
/// from it: jumps within a function are, jumps to others are often not.
#[inline(always)]
fn is_near(rel: u32) -> bool {
    rel.wrapping_add(1 << 15) < 1 << 16
}

// Limits on a block of `n` bytes. They let the decoder restore a block where it
// was decoded, with little more memory than what the operands take. A filtered
// block is never larger than the block either.

/// The most bytes of operands that may leave a block. In programs it is about a
/// quarter.
fn most_operands(n: usize) -> usize {
    n / 2
}

/// The most bytes of operands and of relocations in one run, of which [`APART`]
/// bytes each count.
fn most_apart(n: usize) -> usize {
    n / 4 * 3
}

/// Bytes of a relocation that the decoder has to keep apart.
const APART: usize = 16;

/// What a run holds: machine code, or a table of numbers that comes with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    X86,
    X64,
    /// 64-bit code that no linker has seen yet: the targets of calls and the
    /// addresses of data are not in it.
    Unlinked,
    /// Relocations of 64-bit ELF files: a place, a type and an addend.
    Relocations,
    /// Pairs of 32-bit numbers that both grow, such as the index of the unwind
    /// tables: a function and its entry.
    Pairs,
    /// The entries of the unwind tables.
    Unwind,
    Arm64,
}

impl Kind {
    fn is_x86(self) -> bool {
        matches!(self, Kind::X86 | Kind::X64 | Kind::Unlinked)
    }

    fn long(self) -> bool {
        self != Kind::X86
    }

    /// For each kind of operand, all ones if it is relative to the end of the
    /// instruction.
    fn relative(self) -> [usize; 8] {
        let mut t = [0; 8];
        t[JUMP] = !0;
        if self != Kind::Unlinked {
            t[CALL] = !0;
        }
        if self == Kind::X64 {
            t[ADDR] = !0;
        }
        t
    }

    /// The first record of a table starts less than this into its run. Code has
    /// none.
    fn first(self) -> Option<usize> {
        match self {
            Kind::Relocations => Some(24),
            Kind::Pairs => Some(8),
            Kind::Unwind => Some(UNIT),
            _ => None,
        }
    }
}

/// A stretch of machine code or of a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub from: usize,
    pub to: usize,
    pub kind: Kind,
    /// Where the addresses in code count from, at or before its start. Where
    /// the first record of a table is.
    pub base: usize,
}

impl Run {
    /// Bytes of it that the decoder has to keep apart.
    fn apart(&self) -> usize {
        match self.kind {
            Kind::Relocations => self.to.saturating_sub(self.base) / 24 * APART,
            _ => 0,
        }
    }
}

/// What an opcode says for or against machine code: a few make up half of what
/// compilers write and are rare in other data, some are common in both, and
/// the others are rare in code.
static TELLS: [i8; 256] = tells();

const fn tells() -> [i8; 256] {
    let mut t = [-1; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = match i as u8 {
            0x0F | 0x83 | 0x85 | 0x89 | 0x8B | 0x8D | 0xC4 | 0xC5 | 0xC7 | 0xE8 | 0xE9 => 1,
            0x01 | 0x03 | 0x09 | 0x21 | 0x24 | 0x29 | 0x2B | 0x2E | 0x31 | 0x33 | 0x39 => 0,
            0x3B | 0x3D | 0x50..=0x5F | 0x62 | 0x63 | 0x66 | 0x68 | 0x6A | 0x72..=0x77 => 0,
            0x7E..=0x81 | 0x84 | 0x88 | 0x8A | 0x90 | 0xA1 | 0xA8 | 0xB8..=0xC1 | 0xC3 => 0,
            0xC6 | 0xCC | 0xD1 | 0xD3 | 0xEB | 0xF0 | 0xF2 | 0xF3 | 0xF6 | 0xF7 | 0xFF => 0,
            _ => -1,
        };
        i += 1;
    }
    t
}

/// What a few instructions tell about a unit, or those of several.
#[derive(Clone, Copy, Default)]
struct Look {
    seen: i32,
    /// Those that speak for machine code less those that speak against it.
    score: i32,
    /// Those with a REX prefix.
    rex: i32,
    /// Calls, and those of them without a target.
    calls: i32,
    open: i32,
}

/// Looks at a few instructions in each quarter of a unit: 16 or 32 in all if
/// they leave no doubt that this is other data or code, and up to 128 if they
/// do or would end a run.
fn look(unit: &[u8], begun: bool) -> Look {
    let mut l = Look::default();
    let mut at = [0, 1, 2, 3].map(|i| i * unit.len() / 4);
    for round in 1..=32 {
        for p in &mut at {
            let Some(w) = unit.get(*p..*p + 8) else {
                continue;
            };
            let w = u64::from_le_bytes(w.try_into().unwrap());
            let rex = w & 0xF0 == 0x40;
            let op = w >> (8 * rex as u32);
            l.seen += 1;
            l.rex += rex as i32;
            l.score += match op as u8 {
                // Bytes that data is filled with. Zeros stand between functions
                // in some programs.
                0x00 if op as u16 == 0 => 0,
                0x0F if op as u16 <= 0x0F0F => -1,
                0xFF if op as u16 == 0xFFFF => -1,
                // EVEX has some fixed bits, which text rarely matches.
                0x62 if op & 0x04_0800 == 0x04_0000 => 1,
                op => TELLS[op as usize] as i32,
            };
            if op as u8 == 0xE8 {
                l.calls += 1;
                // Object files have 0 or -4 in place of a target.
                l.open += matches!((op >> 8) as u32, 0 | 0xFFFF_FFFC) as i32;
            }
            *p += (layout(w, true) & 31) as usize;
        }
        let no = !begun && l.score < -l.seen / 4;
        if round % 4 == 0 && no || round % 8 == 0 && l.score > l.seen / 4 {
            break;
        }
    }
    l
}

impl Look {
    fn plus(self, l: Look) -> Look {
        Look {
            seen: self.seen + l.seen,
            score: self.score + l.score,
            rex: self.rex + l.rex,
            calls: self.calls + l.calls,
            open: self.open + l.open,
        }
    }

    fn kind(self) -> Kind {
        if self.rex < self.seen / 32 {
            Kind::X86
        } else if self.open > self.calls / 2 {
            Kind::Unlinked
        } else {
            Kind::X64
        }
    }
}

/// Whether a unit holds ARM64 code, going by 16 words of each quarter, which
/// [`look`] has seen, too. One of ten instructions is a move between
/// registers, a return or for the frame pointer, and most bits of those are
/// always the same.
fn is_arm64(unit: &[u8], begun: bool) -> bool {
    let (mut seen, mut open) = (0, 0);
    for quarter in unit.chunks(UNIT / 4) {
        let Some(words) = quarter.first_chunk::<64>() else {
            break;
        };
        // The compiler makes vectors of this.
        for w in words.as_chunks::<4>().0 {
            let w = u32::from_le_bytes(*w);
            let mov = w & 0x7FE0_FFE0 == 0x2A00_03E0;
            let frame = w & 0xFE00_7FFF == 0xA800_7BFD;
            let ret = w == 0xD65F_03C0;
            seen += (mov | frame | ret) as u32;
            open += (w == 0x9400_0000) as u32;
        }
    }
    // Before linking, calls have no target, and there is nothing to gain.
    open == 0 && seen >= if begun { 1 } else { 2 }
}

/// Whether a unit is plain text, going by the first bytes of each quarter.
/// That is quick to tell, and code and tables never look like it.
fn is_text(unit: &[u8]) -> bool {
    unit.chunks(UNIT / 4).all(|quarter| {
        let Some(bytes) = quarter.first_chunk::<32>() else {
            return false;
        };
        // The compiler makes a vector of this.
        (bytes.iter()).fold(true, |all, b| all & (b'\t'..0x80).contains(b))
    })
}

/// If a unit is part of a table of numbers that grow, says of which kind and
/// how far into the unit the first record is.
fn numbers(unit: &[u8]) -> Option<(Kind, usize)> {
    let words = unit.as_chunks::<4>().0;
    let word = |i: usize| u32::from_le_bytes(words[i]);
    // How much a word is more than the one `size` before.
    let growth = |i: usize, size: usize| word(i + size).wrapping_sub(word(i));
    fn fits(records: usize, test: impl Fn(usize) -> bool) -> bool {
        let n = records.saturating_sub(1);
        let mut bad = (0..n).filter(|&i| !test(i));
        // One of eight may fail, among the first and in all.
        n >= 8 && bad.clone().take_while(|&i| i < 8).nth(1).is_none() && bad.nth(n / 8).is_none()
    }
    for skip in 0..6 {
        // Places are multiples of eight. This tells them from the addresses of
        // strings, which are in tables much like this.
        let test = |i: usize| {
            let i = skip + 6 * i;
            let alike = growth(i + 2, 6) == 0 && growth(i + 3, 6) == 0;
            let grows = growth(i, 6).wrapping_sub(1) < 1 << 16;
            alike && word(i + 2) != 0 && grows && (word(i) | growth(i, 6)) % 8 == 0
        };
        if fits(words.len().saturating_sub(skip) / 6, test) {
            return Some((Kind::Relocations, 4 * skip));
        }
    }
    // It does not matter which of a pair comes first.
    let grows = |i| growth(i, 2).wrapping_sub(1) < 1 << 20;
    let test = |i| grows(2 * i) && grows(2 * i + 1);
    fits(words.len() / 2, test).then_some((Kind::Pairs, 0))
}

/// If unwind entries start soon after `from`, says where the first one is and
/// where they end.
fn entries(raw: &[u8], from: usize) -> Option<(usize, usize)> {
    let word = |p: usize| {
        let b = raw.get(p..)?.first_chunk()?;
        Some(u32::from_le_bytes(*b) as usize)
    };
    let size = |p: usize| word(p).filter(|&n| n % 4 == 0 && (16..1 << 16).contains(&n));
    for (i, n) in raw.get(from..from + 256)?.as_chunks().0.iter().enumerate() {
        // Most other data stops here.
        if u32::from_le_bytes(*n) & 0xFFFF_0003 != 0 {
            continue;
        }
        let first = from + 4 * i;
        let (mut p, mut last) = (first, None);
        let (mut all, mut functions) = (0, 0);
        // Few of the first entries are shared ones.
        while all < 16 || functions >= 8 {
            let (Some(n), Some(back)) = (size(p), word(p + 4)) else {
                break;
            };
            if back == 0 {
                // The version comes next.
                if raw.get(p + 8) != Some(&1) {
                    break;
                }
            } else {
                // The entry it shares is the same as before, or is in sight.
                let shared = (p + 4).wrapping_sub(back);
                let is_shared = |p| size(p).is_some() && word(p + 4) == Some(0);
                // Before a program is linked, the function is 0.
                if last != Some(shared) && !is_shared(shared) || word(p + 8) == Some(0) {
                    break;
                }
                last = Some(shared);
                functions += 1;
            }
            if raw.len() - p - 4 < n {
                break;
            }
            p += 4 + n;
            all += 1;
        }
        if functions >= 8 {
            return Some((first, p));
        }
    }
    None
}

/// What the unit at `from` holds, where its first record is and where that
/// ends. `on` is the kind of the run that ends here, and `sum` is what has
/// been seen of it.
fn holds(
    raw: &[u8],
    from: usize,
    on: Option<Kind>,
    sum: &mut Look,
) -> Option<(Kind, usize, usize)> {
    let to = (from + UNIT).min(raw.len());
    let unit = &raw[from..to];
    // Jump tables and the like within code should not end a run: it takes less
    // to go on than to begin.
    if on.is_some_and(Kind::is_x86) {
        let l = look(unit, true);
        *sum = sum.plus(l);
        return (l.score > -l.seen / 8).then(|| (sum.kind(), from, to));
    }
    if on == Some(Kind::Arm64) && is_arm64(unit, true) {
        return Some((Kind::Arm64, from, to));
    }
    if is_text(unit) {
        return None;
    }
    if let Some((kind, skip)) = numbers(unit) {
        return Some((kind, from + skip, to));
    }
    if let Some((first, end)) = entries(raw, from) {
        return Some((
            Kind::Unwind,
            first,
            end.next_multiple_of(UNIT).min(raw.len()),
        ));
    }
    *sum = look(unit, false);
    if sum.score > sum.seen / 16 {
        return Some((sum.kind(), from, to));
    }
    is_arm64(unit, false).then_some((Kind::Arm64, from, to))
}

/// Adds the runs of code and tables in a block to `runs`, which is empty.
fn find(raw: &[u8], runs: &mut Vec<Run>) {
    let mut sum = Look::default();
    // Where the last code ends, and where its program begins.
    let (mut last, mut base) = (0, 0);
    // In a large block, only every other unit is looked at until one holds
    // something. All units before `next` have been looked at.
    let stride = if raw.len() < 1 << 20 { UNIT } else { 2 * UNIT };
    let (mut from, mut next, mut sure) = (0, 0, 0);
    while from < raw.len() {
        let run = runs.last_mut().filter(|r| r.to == from);
        let on = run.as_ref().map(|r| r.kind);
        let Some((kind, first, to)) = holds(raw, from, on, &mut sum) else {
            next = from + UNIT;
            from += if from < sure { UNIT } else { stride };
            continue;
        };
        if next < from {
            // It may have started in a unit that was left out.
            (from, sure) = (next, from);
            continue;
        }
        let same = |r: &Run| match kind.first() {
            None => r.kind == kind || r.kind.is_x86() && kind.is_x86(),
            // The records of unwind entries have been followed to their end.
            Some(size) => {
                r.kind == kind && kind != Kind::Unwind && (first - r.base).is_multiple_of(size)
            }
        };
        match run {
            Some(r) if same(r) => {
                r.kind = kind;
                r.to = to;
            }
            _ => {
                if kind.first().is_none() {
                    base = program(&raw[last..from]).map_or(base, |p| last + p);
                }
                runs.push(Run {
                    from,
                    to,
                    kind,
                    base: kind.first().map_or(base, |_| first),
                });
            }
        }
        if kind.first().is_none() {
            last = to;
        }
        (from, next) = (to, to);
    }
}

/// Where the last program in `gap` starts, going by the headers of ELF and
/// Windows files. Archives put them at multiples of four or more.
fn program(gap: &[u8]) -> Option<usize> {
    let i = (gap.as_chunks::<4>().0.iter()).rposition(|w| matches!(w, b"\x7FELF" | b"MZ\x90\0"))?;
    Some(4 * i)
}

#[inline(always)]
unsafe fn load<T: Copy>(p: *const u8) -> T {
    // SAFETY: the caller vouches for the range.
    unsafe { p.cast::<T>().read_unaligned() }
}
#[inline(always)]
unsafe fn store<T: Copy>(p: *mut u8, v: T) {
    // SAFETY: the caller vouches for the range.
    unsafe { p.cast::<T>().write_unaligned(v) }
}

/// Finds machine code and tables and filters them. Keep one per thread to
/// reuse its buffers.
pub(crate) struct Encoder {
    /// The filtered block. There is room for the other streams before the main
    /// one. Until the end, pages of those are there as they fill up.
    buf: Vec<u8>,
    at: std::ops::Range<usize>,
    /// The operands that do not fill a page yet, a window for each kind.
    windows: Vec<u8>,
    /// The stream of each page.
    pages: Vec<u8>,
    /// Where each page goes.
    places: Vec<u32>,
    runs: Vec<Run>,
    fast_x86: bool,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            buf: Vec::new(),
            at: 0..0,
            windows: Vec::new(),
            pages: Vec::new(),
            places: Vec::new(),
            runs: Vec::new(),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Filters `raw` if there is enough in it to gain from that. Appends the
    /// side information to `info` and returns the filtered block.
    pub(crate) fn forward(&mut self, raw: &[u8], info: &mut Vec<u8>) -> Option<&[u8]> {
        self.runs.clear();
        self.runs.reserve(raw.len().div_ceil(UNIT));
        find(raw, &mut self.runs);
        let found: usize = self.runs.iter().map(|r| r.to - r.from).sum();
        // Less than this is not worth one more copy of the block.
        if found <= raw.len() / 128 {
            return None;
        }
        if self.apply(raw, info, false).is_none() && self.apply(raw, info, true).is_none() {
            // This much of a block is never operands, so it is no code. There
            // can still be tables.
            self.runs.retain(|r| !r.kind.is_x86());
            if self.runs.is_empty() {
                return None;
            }
            self.apply(raw, info, true)?;
        }
        Some(&self.buf[self.at.clone()])
    }

    /// Filters `raw`, which has code and tables where `self.runs` says. Gives up
    /// if that makes it longer, which it cannot if `far` says to store the
    /// targets of all jumps.
    fn apply(&mut self, raw: &[u8], info: &mut Vec<u8>, far: bool) -> Option<()> {
        let n = raw.len();
        let most = most_operands(n);
        if self.buf.len() < most + n + SLACK {
            self.buf = vec![0; most + n + SLACK];
            self.pages = Vec::with_capacity(most / PAGE);
            self.places = Vec::with_capacity(most / PAGE);
        }
        self.windows.resize(WINDOWS * WINDOW, 0);
        self.pages.clear();
        let (room, main) = self.buf.split_at_mut(most);
        let mut e = Fold {
            raw,
            main,
            mp: 0,
            windows: &mut self.windows,
            cur: std::array::from_fn(|k| k * WINDOW),
            last: 0,
            far,
            room,
            pages: &mut self.pages,
            full: false,
            relative: [0; 8],
            base: 0,
        };
        let (mut p, mut apart) = (0, 0);
        for r in &self.runs {
            e.plain(p, r.from);
            p = r.to;
            if !r.kind.is_x86() {
                apart = apart.max(r.apart());
                e.in_place(r);
                continue;
            }
            e.relative = r.kind.relative();
            e.base = r.base;
            match (self.fast_x86, r.kind.long()) {
                // SAFETY: `fast_x86` is set only on CPUs with these features.
                #[cfg(target_arch = "x86_64")]
                (true, true) => unsafe { x86::fold::<true>(&mut e, r.from, r.to) },
                // SAFETY: as above.
                #[cfg(target_arch = "x86_64")]
                (true, false) => unsafe { x86::fold::<false>(&mut e, r.from, r.to) },
                (_, true) => e.run::<true>(r.from, r.to),
                (_, false) => e.run::<false>(r.from, r.to),
            }
        }
        e.plain(p, n);
        let (n_main, full) = (e.mp, e.full);
        let rest = e.cur;
        let mut sizes: [usize; STREAMS] =
            std::array::from_fn(|s| rest[WINDOW_OF[s]] - WINDOW_OF[s] * WINDOW);
        for &s in &self.pages {
            sizes[s as usize] += PAGE;
        }
        // What has left the block, and what has come of that.
        let total = sizes.iter().sum::<usize>();
        let gone = n - n_main;
        if full || gone > most || gone + apart > most_apart(n) || total > gone {
            return None;
        }
        self.gather(&sizes, most);
        self.at = most - total..most + n_main;

        let counts: [usize; STREAMS] = std::array::from_fn(|s| sizes[s] / UNITS[s]);
        for c in counts {
            varint::put(info, c as u64);
        }
        varint::put(info, self.runs.len() as u64);
        let mut p = 0;
        for r in &self.runs {
            varint::put(info, ((r.from - p) / UNIT) as u64);
            let len = (r.to - r.from).div_ceil(UNIT);
            varint::put(info, (len << 3 | r.kind as usize) as u64);
            varint::put(info, r.from.abs_diff(r.base) as u64);
            p = r.from + len * UNIT;
        }
        Some(())
    }
}

impl Encoder {
    /// Puts the pages in order and the streams, which have these sizes, right
    /// before `end`.
    fn gather(&mut self, sizes: &[usize; STREAMS], end: usize) {
        let mut next = [0u32; STREAMS];
        for &s in &self.pages {
            next[s as usize] += 1;
        }
        let mut at = 0;
        let whole = next.map(|n| n as usize * PAGE);
        for n in &mut next {
            at += std::mem::replace(n, at);
        }
        self.places.clear();
        for &s in &self.pages {
            self.places.push(next[s as usize]);
            next[s as usize] += 1;
        }
        // Each swap brings at least one page to its place.
        let pages = self.buf.as_chunks_mut::<PAGE>().0;
        for i in 0..self.places.len() {
            while self.places[i] as usize != i {
                let to = self.places[i] as usize;
                let [a, b] = pages.get_disjoint_mut([i, to]).expect("two places");
                a.swap_with_slice(b);
                self.places.swap(i, to);
            }
        }
        let (mut from, mut to) = (self.pages.len() * PAGE, end);
        for s in (0..STREAMS).rev() {
            let rest = sizes[s] - whole[s];
            let window = WINDOW_OF[s] * WINDOW;
            to -= rest;
            self.buf[to..to + rest].copy_from_slice(&self.windows[window..window + rest]);
            from -= whole[s];
            to -= whole[s];
            self.buf.copy_within(from..from + whole[s], to);
        }
    }
}

/// Operands leave their windows a page at a time.
const PAGE: usize = 1 << 12;
/// The size of a window. After a page, it has room for what [`AHEAD`] and a few
/// more bytes of code can have: an operand of up to eight bytes for every five.
const WINDOW: usize = 2 * PAGE;
/// There is a window for each kind of operand. Those for `NONE` and `REST` are
/// for no operand and for units of jumps, and the last is for far targets.
const WINDOWS: usize = 9;
const UNITS_WINDOW: usize = REST;
const FARS_WINDOW: usize = 8;
/// The window of each stream.
const WINDOW_OF: [usize; STREAMS] = [WIDE, IMMED, DISP32, ADDR, CALL, FARS_WINDOW, UNITS_WINDOW];

/// Restores filtered blocks. Keep one per thread to reuse its buffers.
///
/// A filtered block is decoded to the end of the output. Then the operands move
/// out of there. What has been restored can never get ahead of the main stream,
/// because all that it can gain is the size of the operands, and it starts that
/// far behind.
pub(crate) struct Decoder {
    /// Operands by kind, with targets in place of jumps, and then room for a
    /// run of relocations.
    ops: Vec<u32>,
    runs: Vec<Run>,
    /// Bytes in the block, in the filtered block and in its streams.
    raw: usize,
    filtered: usize,
    sizes: [usize; STREAMS],
    fast_x86: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            ops: Vec::new(),
            runs: Vec::new(),
            raw: 0,
            filtered: 0,
            sizes: [0; STREAMS],
            fast_x86: crate::cpu::fast_x86(),
        }
    }
}

impl Decoder {
    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Reads the side information of a block of `n` bytes from the front of
    /// `src` and returns its size.
    pub(crate) fn begin(&mut self, src: &[u8], n: usize) -> Result<usize, Error> {
        let mut p = 0;
        let mut number = |max: usize| -> Result<usize, Error> {
            let (v, k) = varint::get(&src[p..]).ok_or(Error::Corrupt)?;
            p += k;
            if v > max as u64 {
                return Err(Error::Corrupt);
            }
            Ok(v as usize)
        };
        let (mut main, mut total) = (n, 0);
        for (s, size) in self.sizes.iter_mut().enumerate() {
            let c = number(n / 5)?;
            *size = c * UNITS[s];
            total += *size;
            // Far targets are only another place for what jumps have.
            let raw = [8, 4, 4, 4, 4, 0, 4][s];
            main = main.checked_sub(raw * c).ok_or(Error::Corrupt)?;
        }
        if self.sizes[JUMPS] == 0 {
            // That is, unless no jump has a unit.
            main = main.checked_sub(self.sizes[FARS]).ok_or(Error::Corrupt)?;
        }
        total += main;
        if total > n || n - main > most_operands(n) {
            return Err(Error::Corrupt);
        }

        let units = n.div_ceil(UNIT);
        let runs = number(units)?;
        self.runs.clear();
        self.runs.reserve(units);
        let mut at = 0;
        for _ in 0..runs {
            at += number(units - at)?;
            let x = number(8 * (units - at) + 7)?;
            let kind = match x & 7 {
                0 => Kind::X86,
                1 => Kind::X64,
                2 => Kind::Unlinked,
                3 => Kind::Relocations,
                4 => Kind::Pairs,
                5 => Kind::Unwind,
                6 => Kind::Arm64,
                _ => return Err(Error::Corrupt),
            };
            let from = (at * UNIT).min(n);
            at += x >> 3;
            if at > units {
                return Err(Error::Corrupt);
            }
            let to = (at * UNIT).min(n);
            let base = match kind.first() {
                None => from - number(from)?,
                Some(size) => from + number(size - 1)?,
            };
            let run = Run {
                from,
                to,
                kind,
                base,
            };
            if n - main + run.apart() > most_apart(n) {
                return Err(Error::Corrupt);
            }
            self.runs.push(run);
        }

        // As much as any block of this size needs.
        let most = (most_apart(n) + SLACK).div_ceil(4);
        if self.ops.len() < most {
            self.ops = vec![0; most];
        }
        (self.raw, self.filtered) = (n, total);
        Ok(p)
    }

    /// Where the filtered block has to go after [`begin`](Self::begin). `out`
    /// must have the size that `begin` was told.
    pub(crate) fn filtered<'a>(&self, out: &'a mut [u8]) -> &'a mut [u8] {
        assert_eq!(out.len(), self.raw);
        &mut out[self.raw - self.filtered..]
    }

    /// Restores the block from the filtered one, which is where
    /// [`filtered`](Self::filtered) says.
    pub(crate) fn inverse(&mut self, out: &mut [u8]) -> Result<(), Error> {
        assert_eq!(out.len(), self.raw);
        let mut at = self.raw - self.filtered;
        let streams = self.sizes.map(|s| {
            at += s;
            at - s..at
        });
        let plain = streams[FARS].start - streams[0].start;
        let (jumps, copied) = match self.sizes[JUMPS] {
            0 => (self.sizes[FARS] / 4, plain + self.sizes[FARS]),
            units => (units / UNITS[JUMPS], plain),
        };
        // Everything is a multiple of four bytes.
        let (ops, scratch) = (self.ops).split_at_mut(plain / 4 + jumps + SLACK / 4);
        for (o, b) in ops
            .iter_mut()
            .zip(out[streams[0].start..][..copied].as_chunks().0)
        {
            *o = u32::from_ne_bytes(*b);
        }
        let all = out.as_ptr_range();
        let ptr = |i: usize| all.start.wrapping_add(i);
        let fars = [ptr(streams[FARS].start), ptr(streams[FARS].end)];
        // SAFETY: both streams are in the output. After them is the main stream,
        // which is at least as long as all operands: if there is a jump, that
        // is four bytes or more.
        unsafe {
            if copied == plain {
                let targets = &mut ops[plain / 4..][..jumps];
                read_jumps(targets, ptr(streams[JUMPS].start), fars)?
            }
        };
        let ptr = |i: usize| ops.as_ptr().wrapping_add(i).cast::<u8>();
        let cursor = |s: usize| {
            let from = (streams[s].start - streams[0].start) / 4;
            [ptr(from), ptr(from + streams[s].len() / 4)]
        };
        // By kind of operand.
        let cur_end = [
            [ptr(0); 2],
            cursor(CALLS),
            cursor(DISPS),
            cursor(ADDRS),
            cursor(IMMS),
            [ptr(plain / 4), ptr(plain / 4 + jumps)],
            cursor(WIDES),
            [ptr(0); 2],
        ];
        let mut u = Unfold {
            window: &mut [0; AHEAD + PAST],
            lo: 0,
            hi: 0,
            cur: cur_end.map(|c| c[0]),
            end: cur_end.map(|c| c[1]),
            mp: at,
            out,
            scratch,
            relative: [0; 8],
            base: 0,
        };
        let mut p = 0;
        for r in &self.runs {
            u.plain(p, r.from)?;
            p = r.to;
            if !r.kind.is_x86() {
                u.in_place(r)?;
                continue;
            }
            u.relative = r.kind.relative();
            u.base = r.base;
            match (self.fast_x86, r.kind.long()) {
                // SAFETY: `fast_x86` is set only on CPUs with these features.
                #[cfg(target_arch = "x86_64")]
                (true, true) => unsafe { x86::unfold::<true>(&mut u, r.from, r.to) },
                // SAFETY: as above.
                #[cfg(target_arch = "x86_64")]
                (true, false) => unsafe { x86::unfold::<false>(&mut u, r.from, r.to) },
                (_, true) => u.run::<true>(r.from, r.to),
                (_, false) => u.run::<false>(r.from, r.to),
            }?;
        }
        u.plain(p, self.raw)?;
        u.cur[REST] = u.end[REST];
        if u.cur != u.end || u.lo != u.hi || u.mp != u.out.len() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// Bytes after those that the decoder parses ahead in its window of the main
/// stream. What has been restored can end right where the next main byte is, and
/// copies write a few bytes more. So main bytes are read from the output only
/// when this far ahead.
const PAST: usize = 128;

/// Turns jump units into big-endian targets.
///
/// # Safety
/// Two bytes for each target must be readable at `units`, and in `fars`, which
/// is the start and the end of a stream, everything and four bytes more.
#[inline(always)]
unsafe fn read_jumps(
    targets: &mut [u32],
    mut units: *const u8,
    [mut fars, end]: [*const u8; 2],
) -> Result<(), Error> {
    let mut last = 0u32;
    for t in targets {
        // SAFETY: `fars` is not past the end. Everything else is as the caller
        // promises.
        unsafe {
            let u = u16::from_be(load(units)) as u32;
            units = units.add(2);
            let far: u32 = u32::from_be(load(fars));
            let is_far = u >= FAR;
            fars = fars.add(4 * (is_far && fars < end) as usize);
            let near = last.wrapping_add(u).wrapping_sub(NEAR);
            let to = if is_far { far } else { near };
            last = if is_far && u & 1 == 0 { last } else { to };
            *t = to.to_be();
        }
    }
    if fars != end {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// Turns records of three words into three columns, with the differences of
/// the first words from the ones before in place of those.
fn split(raw: &[u8], out: &mut [u8]) {
    let n = raw.len() / 24 * 8;
    let (places, rest) = out.split_at_mut(n);
    let (types, addends) = rest.split_at_mut(n);
    let columns = (places.as_chunks_mut().0.iter_mut())
        .zip(types.as_chunks_mut::<8>().0)
        .zip(addends.as_chunks_mut::<8>().0);
    let mut last = 0u64;
    for (r, ((p, t), a)) in raw.as_chunks::<24>().0.iter().zip(columns) {
        let place = u64::from_le_bytes(r[..8].try_into().unwrap());
        *p = place.wrapping_sub(last).to_le_bytes();
        last = place;
        t.copy_from_slice(&r[8..16]);
        a.copy_from_slice(&r[16..]);
    }
}

/// Undoes [`split`] in place. `scratch` must have room for [`APART`] bytes of
/// each record.
fn unsplit(out: &mut [u8], scratch: &mut [u32]) {
    let n = out.len() / 24;
    let scratch = &mut scratch[..n * APART / 4];
    for (s, b) in scratch.iter_mut().zip(out.as_chunks().0) {
        *s = u32::from_le_bytes(*b);
    }
    let (places, types) = scratch.split_at(2 * n);
    let columns = (places.as_chunks::<2>().0.iter()).zip(types.as_chunks::<2>().0);
    let bytes = |w: &[u32; 2]| (w[0] as u64 | (w[1] as u64) << 32).to_le_bytes();
    let mut last = 0u64;
    for (i, (place, typ)) in columns.enumerate() {
        // Record `i` ends before the next addend, and those are all that is
        // still read from here.
        let at = n * APART + 8 * i;
        let addend: [u8; 8] = out[at..at + 8].try_into().unwrap();
        last = last.wrapping_add(u64::from_le_bytes(bytes(place)));
        let record = &mut out[24 * i..24 * i + 24];
        record[..8].copy_from_slice(&last.to_le_bytes());
        record[8..16].copy_from_slice(&bytes(typ));
        record[16..].copy_from_slice(&addend);
    }
}

/// Makes both numbers of each pair what they are more than those of the pair
/// before, or undoes that if `back` is set.
fn pairs(t: &mut [u8], back: bool) {
    let mut last = [0u32; 2];
    for r in t.as_chunks_mut::<8>().0 {
        for (b, last) in r.as_chunks_mut().0.iter_mut().zip(&mut last) {
            let v = u32::from_le_bytes(*b);
            let new = v.wrapping_add(if back { *last } else { last.wrapping_neg() });
            *b = new.to_le_bytes();
            *last = if back { new } else { v };
        }
    }
}

/// Rewrites unwind entries, or restores them if `back` is set.
fn unwind(t: &mut [u8], back: bool) {
    // The last shared entry, the end of the last function and the last
    // exception table, counted from the start of `t`.
    let (mut shared, mut end, mut table) = (0u32, 0u32, 0u32);
    let mut p = 0;
    while let Some(n) = t[p..].first_chunk() {
        let n = u32::from_le_bytes(*n) as usize;
        p += 4;
        let Some(e) = t[p..].get_mut(..n) else {
            break;
        };
        let at = p as u32;
        p += n;
        let word = |e: &[u8], i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap());
        if n < 16 || word(e, 0) == 0 {
            continue;
        }
        // Doing this twice changes nothing.
        let turn = at.wrapping_sub(shared).wrapping_add(1);
        let old = word(e, 0);
        let new = if old == turn {
            old
        } else {
            turn.wrapping_sub(old)
        };
        e[..4].copy_from_slice(&new.to_le_bytes());
        shared = at.wrapping_sub(if back { new } else { old });
        // Turns the way from here to an address into that from `last`, or back.
        let turn = |e: &mut [u8], i: usize, last: u32| {
            let here = at.wrapping_add(i as u32);
            let (from, to) = if back { (last, here) } else { (here, last) };
            let address = word(e, i).wrapping_add(from);
            e[i..i + 4].copy_from_slice(&address.wrapping_sub(to).to_le_bytes());
            address
        };
        end = turn(e, 4, end).wrapping_add(word(e, 8));
        if n > 16 && e[12] == 4 {
            table = turn(e, 13, table);
        }
    }
}

/// Turns the distances in ARM64 code into addresses, or back if `back` is set.
/// The code starts `pc` bytes after the base.
fn arm64(code: &mut [u8], pc: usize, back: bool) {
    for (i, b) in code.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let w = u32::from_le_bytes(*b);
        let pc = (pc / 4 + i) as u32;
        let more = |v: u32, d: u32| v.wrapping_add(if back { d.wrapping_neg() } else { d });
        let call = w & 0xFC00_0000 | more(w, pc) & 0x03FF_FFFF;
        // The low two bits of a page are not next to the others.
        let page = more(w >> 3 & 0x1F_FFFC | w >> 29 & 3, pc >> 10);
        let adrp = w & 0x9F00_001F | (page & 3) << 29 | (page & 0x1F_FFFC) << 3;
        let new = if w >> 26 == 0b10_0101 {
            call
        } else if w & 0x9F00_0000 == 0x9000_0000 {
            adrp
        } else {
            w
        };
        *b = new.to_le_bytes();
    }
}

/// Where the encoder has got to.
struct Fold<'a> {
    raw: &'a [u8],
    main: &'a mut [u8],
    mp: usize,
    windows: &'a mut [u8],
    /// Where in those the next operand of each kind goes.
    cur: [usize; WINDOWS],
    /// The jump that the next one counts from.
    last: u32,
    /// Whether all jumps are stored as far ones, and then without units.
    far: bool,
    /// Room for pages, and the stream of each.
    room: &'a mut [u8],
    pages: &'a mut Vec<u8>,
    /// Whether that was not enough.
    full: bool,
    /// See [`Kind::relative`].
    relative: [usize; 8],
    base: usize,
}

/// Bytes the encoder keeps for an operand, by kind. For jumps that is the
/// target and whether it is near.
static KEPT: [usize; 8] = [0, 4, 4, 4, 4, 8, 8, 0];

/// An operand and whether it is near, as the encoder keeps them: two words,
/// big-endian.
#[inline(always)]
fn kept(v: u32, near: bool) -> u64 {
    ((v as u64) << 32 | near as u64).to_be()
}

impl Fold<'_> {
    /// Copies bytes as they are.
    fn plain(&mut self, from: usize, to: usize) {
        let n = to - from;
        self.main[self.mp..self.mp + n].copy_from_slice(&self.raw[from..to]);
        self.mp += n;
    }

    /// Rewrites a run that stays in one piece.
    fn in_place(&mut self, r: &Run) {
        let first = r.base.clamp(r.from, r.to);
        self.plain(r.from, r.to);
        let out = &mut self.main[self.mp - (r.to - first)..self.mp];
        match r.kind {
            Kind::Relocations => split(&self.raw[first..r.to], out),
            Kind::Pairs => pairs(out, false),
            Kind::Unwind => unwind(out, false),
            _ => arm64(out, first - r.base, false),
        }
    }

    /// # Safety
    /// [`flush`](Self::flush) must have been called since no more than [`AHEAD`]
    /// and 64 bytes of code, and there must have been five of them for each
    /// operand.
    #[inline(always)]
    unsafe fn put(&mut self, kind: usize, v: u64) {
        debug_assert!(self.cur[kind] + 8 <= (kind + 1) * WINDOW);
        // SAFETY: less than a page was in each window after the flush, and since
        // then came less than another.
        unsafe { store(self.windows.as_mut_ptr().add(self.cur[kind]), v) };
        self.cur[kind] += KEPT[kind];
    }

    /// Turns jumps into units and far targets, and takes full pages out of the
    /// windows.
    fn flush(&mut self) {
        let (jumps, rest) = self.windows.split_at_mut(UNITS_WINDOW * WINDOW);
        let jumps = &jumps[JUMP * WINDOW..self.cur[JUMP]];
        self.cur[JUMP] = JUMP * WINDOW;
        for j in jumps.as_chunks::<8>().0 {
            let j = u64::from_be_bytes(*j);
            let (to, near) = ((j >> 32) as u32, j as u16);
            if self.far {
                let fars = self.cur[FARS_WINDOW] - UNITS_WINDOW * WINDOW;
                rest[fars..fars + 4].copy_from_slice(&to.to_be_bytes());
                self.cur[FARS_WINDOW] += 4;
                continue;
            }
            let v = to.wrapping_sub(self.last).wrapping_add(NEAR);
            let far = v >= FAR;
            let [units, fars] =
                [UNITS_WINDOW, FARS_WINDOW].map(|w| self.cur[w] - UNITS_WINDOW * WINDOW);
            let unit = if far { 0xFFFE | near } else { v as u16 };
            rest[units..units + 2].copy_from_slice(&unit.to_be_bytes());
            rest[fars..fars + 4].copy_from_slice(&to.to_be_bytes());
            self.cur[UNITS_WINDOW] += 2;
            self.cur[FARS_WINDOW] += 4 * far as usize;
            self.last = if far && near == 0 { self.last } else { to };
        }
        for (s, w) in WINDOW_OF.into_iter().enumerate() {
            let start = w * WINDOW;
            if self.cur[w] - start < PAGE {
                continue;
            }
            let at = self.pages.len() * PAGE;
            match self.room.get_mut(at..at + PAGE) {
                Some(page) => {
                    page.copy_from_slice(&self.windows[start..start + PAGE]);
                    self.pages.push(s as u8);
                }
                None => self.full = true,
            }
            self.windows.copy_within(start + PAGE..self.cur[w], start);
            self.cur[w] -= PAGE;
        }
    }

    fn run<const LONG: bool>(&mut self, from: usize, to: usize) {
        let mut p = from;
        while to - p >= TAIL {
            let end = (p + AHEAD).min(to - TAIL + 1);
            while p < end {
                // SAFETY: 32 bytes are left in the run, and this is less than
                // `AHEAD` after a flush.
                p += unsafe { self.one::<LONG>(p) };
            }
            self.flush();
        }
        self.plain(p, to);
    }

    /// Takes the operands out of the instruction at `p` and returns its length.
    ///
    /// # Safety
    /// 32 bytes must be left, and [`put`](Self::put) must be allowed.
    #[inline(always)]
    unsafe fn one<const LONG: bool>(&mut self, p: usize) -> usize {
        // SAFETY: 32 bytes are left in the run and the main stream is no
        // longer than what it was made from.
        unsafe {
            let from = self.raw.as_ptr().add(p);
            let to = self.main.as_mut_ptr().add(self.mp);
            let i = Parts::new(layout(u64::from_le(load(from)), LONG));
            store(to, load::<[u8; 16]>(from));
            if i.disp != NONE {
                let v = u32::from_le(load(from.add(i.head)));
                store(to.add(i.head), load::<u64>(from.add(i.head + 4)));
                let next = (p + i.raw - self.base) & self.relative[i.disp];
                self.put(i.disp, kept(v.wrapping_add(next as u32), is_near(v)));
            }
            if i.imm == 1 {
                let v = u32::from_le(load(from.add(i.raw - 4)));
                self.put(IMMED, kept(v, false));
            } else if i.imm == 2 {
                self.put(WIDE, load::<u64>(from.add(i.raw - 8)).swap_bytes());
            }
            self.mp += i.main;
            i.raw
        }
    }
}

/// Where the decoder has got to.
struct Unfold<'a> {
    /// The next main bytes are here from `lo` to `hi`, and the others in `out`
    /// from `mp` on. `lo` is past `hi` if more were used than there are.
    window: &'a mut [u8; AHEAD + PAST],
    lo: usize,
    hi: usize,
    mp: usize,
    /// The next unit of each kind, and the end of its stream. For main bytes
    /// that is in the window, and there is no end.
    cur: [*const u8; 8],
    end: [*const u8; 8],
    out: &'a mut [u8],
    scratch: &'a mut [u32],
    /// See [`Kind::relative`].
    relative: [usize; 8],
    base: usize,
}

impl Unfold<'_> {
    /// Copies bytes as they are.
    fn plain(&mut self, from: usize, to: usize) -> Result<(), Error> {
        self.check()?;
        let k = (to - from).min(self.hi - self.lo);
        self.out[from..from + k].copy_from_slice(&self.window[self.lo..self.lo + k]);
        self.lo += k;
        let n = to - from - k;
        if n > self.out.len() - self.mp {
            return Err(Error::Corrupt);
        }
        self.out.copy_within(self.mp..self.mp + n, from + k);
        self.mp += n;
        Ok(())
    }

    /// Returns where the next `n` main bytes are, with [`PAST`] more. If there
    /// are not as many, the others can be anything. They last until the block is
    /// restored up to `5 * n + PAST` bytes from `op`.
    #[inline(always)]
    fn look_ahead(&mut self, n: usize, op: usize) -> Result<*const u8, Error> {
        self.check()?;
        let have = self.hi - self.lo;
        // Most of the time they can stay where they are. What is in the window
        // is still there, too: nothing was written this far ahead.
        let at = self.mp - have;
        if at > op + 5 * n + 2 * PAST && self.out.len() - at >= n + PAST {
            (self.lo, self.hi, self.mp) = (0, 0, at);
            self.cur[REST] = self.out[at..].as_ptr();
            return Ok(self.cur[REST]);
        }
        self.window.copy_within(self.lo..self.hi, 0);
        let more = (n + PAST).saturating_sub(have);
        let more = more.min(self.out.len() - self.mp);
        let from = &self.out[self.mp..self.mp + more];
        self.window[have..have + more].copy_from_slice(from);
        self.mp += more;
        (self.lo, self.hi) = (0, have + more);
        self.cur[REST] = self.window.as_ptr();
        Ok(self.cur[REST])
    }

    /// Goes past `n` of the bytes that `look_ahead` found, which is no more than
    /// it was asked for and `PAST`.
    #[inline(always)]
    fn skip(&mut self, n: usize) {
        if self.hi == 0 {
            self.mp += n;
        } else {
            self.lo = n;
        }
    }

    /// Restores a run that stayed in one piece.
    fn in_place(&mut self, r: &Run) -> Result<(), Error> {
        let first = r.base.clamp(r.from, r.to);
        self.plain(r.from, r.to)?;
        let out = &mut self.out[first..r.to];
        match r.kind {
            Kind::Relocations => unsplit(out, self.scratch),
            Kind::Pairs => pairs(out, true),
            Kind::Unwind => unwind(out, true),
            _ => arm64(out, first - r.base, true),
        }
        Ok(())
    }

    /// Makes sure that no stream has been read past its end.
    #[inline(always)]
    fn check(&self) -> Result<(), Error> {
        let past = |k: usize| self.cur[k] > self.end[k];
        let over = self.lo > self.hi || self.mp > self.out.len();
        if over || (0..REST).any(past) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn run<const LONG: bool>(&mut self, from: usize, to: usize) -> Result<(), Error> {
        let mut op = from;
        while to - op >= TAIL {
            let base = self.look_ahead(AHEAD, op)?;
            let mut ip = 0;
            while ip < AHEAD && to - op >= TAIL {
                self.check()?;
                // SAFETY: as checked, and 32 bytes are left in the run. The
                // window has more bytes than an instruction after this place.
                op += unsafe { self.one::<LONG>(op) };
                ip = self.cur[REST] as usize - base as usize;
            }
            self.skip(ip);
        }
        self.plain(op, to)
    }

    /// Restores the instruction at `op` and returns its length.
    ///
    /// # Safety
    /// 32 bytes must be left at `op` and in the window, and no other cursor may be
    /// more than SLACK - 16 bytes past its end.
    #[inline(always)]
    unsafe fn one<const LONG: bool>(&mut self, op: usize) -> usize {
        // SAFETY: as the caller promises.
        unsafe {
            let from = self.cur[REST];
            let to = self.out.as_mut_ptr().add(op);
            let i = Parts::new(layout(u64::from_le(load(from)), LONG));
            store(to, load::<[u8; 16]>(from));
            if i.disp != NONE {
                let v = u32::from_be(load(self.cur[i.disp]));
                self.cur[i.disp] = self.cur[i.disp].add(4);
                let next = (op + i.raw - self.base) & self.relative[i.disp];
                store(to.add(i.head), v.wrapping_sub(next as u32).to_le());
                store(to.add(i.head + 4), load::<u64>(from.add(i.head)));
            }
            if i.imm == 1 {
                let v = u32::from_be(load(self.cur[IMMED]));
                self.cur[IMMED] = self.cur[IMMED].add(4);
                store(to.add(i.raw - 4), v.to_le());
            } else if i.imm == 2 {
                let v = u64::from_be(load(self.cur[WIDE]));
                self.cur[WIDE] = self.cur[WIDE].add(8);
                store(to.add(i.raw - 8), v.to_le());
            }
            self.cur[REST] = from.add(i.main);
            i.raw
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    /// A vector of constants, the same in both halves.
    #[derive(Clone, Copy)]
    #[repr(C, align(32))]
    struct Bytes([u8; 32]);

    impl Bytes {
        const fn all(b: u8) -> Self {
            Bytes([b; 32])
        }

        const fn twice(t: [u8; 16]) -> Self {
            let mut v = [0; 32];
            let mut i = 0;
            while i < 32 {
                v[i] = t[i % 16];
                i += 1;
            }
            Bytes(v)
        }
    }

    /// A set of bytes, as two shuffle tables: what the halves of a byte look up
    /// has a bit in common if and only if the byte is in the set.
    #[repr(C)]
    struct Set {
        lo: Bytes,
        hi: Bytes,
    }

    impl Set {
        /// Each group of rows (high halves) with the same columns takes one of
        /// the bits in `free`.
        const fn new(set: &[bool; 256], free: u8) -> Self {
            let (mut lo, mut hi) = ([0; 16], [0; 16]);
            let mut groups = [0u16; 8];
            let mut row = 0;
            while row < 16 {
                let mut columns = 0u16;
                let mut c = 0;
                while c < 16 {
                    columns |= (set[row << 4 | c] as u16) << c;
                    c += 1;
                }
                if columns != 0 {
                    let mut g = 0;
                    while free >> g & 1 == 0 || groups[g] != 0 && groups[g] != columns {
                        g += 1;
                    }
                    groups[g] = columns;
                    hi[row] = 1 << g;
                    let mut c = 0;
                    while c < 16 {
                        lo[c] |= ((columns >> c & 1) as u8) << g;
                        c += 1;
                    }
                }
                row += 1;
            }
            Set {
                lo: Bytes::twice(lo),
                hi: Bytes::twice(hi),
            }
        }
    }

    /// Everything the parser looks up, in a table so that the compiler does
    /// not see through it: it would split the constants up and load them anew
    /// each time, or turn masks into blends, which are slower.
    #[repr(C)]
    struct Tables {
        /// One-byte opcodes with a ModRM byte.
        rm: Set,
        /// Those with a byte of immediate or displacement.
        byte: Set,
        /// Those with a 32-bit immediate, and with bit 4, E8 and E9.
        imm: Set,
        /// All but those that the vector code leaves alone.
        even: Set,
        /// The same for opcodes after 0F.
        two_rm: Set,
        two_even: Set,
        /// What those add without a ModRM byte, by their high half.
        two_base: Bytes,
        /// Classes of ModRM bytes.
        class: Set,
        /// What they add, by class.
        class_step: Bytes,
        iota: Bytes,
        escape: Bytes,
        opsize: Bytes,
        rex: Bytes,
        top4: Bytes,
        rex_w: Bytes,
        mov: Bytes,
        top5: Bytes,
        low3: Bytes,
        five: Bytes,
        base: Bytes,
        call: Bytes,
        immed: Bytes,
        two: Bytes,
        sixteen: Bytes,
        x70: Bytes,
        x80: Bytes,
        limit: Bytes,
        four: Bytes,
    }

    static TABLES: [Tables; 2] = [tables(false), tables(true)];

    /// Bits of a ModRM byte's class: a SIB byte follows, a byte of
    /// displacement, a 32-bit one, an address; and the SIB byte may bring a
    /// 32-bit displacement. The last is worth that in a step.
    const SIB: u8 = 1;
    const DISP8: u8 = 2;
    const DISP4: u8 = 4;
    const RIP: u8 = 8;
    const BASE: u8 = (DISP32 << 4) as u8;

    const fn tables(long: bool) -> Tables {
        let (one, two) = (one(long), two());
        let mut rm = [false; 256];
        let mut byte = [false; 256];
        let mut imm = [false; 256];
        let mut even = [false; 256];
        let mut two_rm = [false; 256];
        let mut two_even = [false; 256];
        let mut i = 0;
        while i < 256 {
            let s = one[i];
            let after = (s >> 12 & 15) - (s >> 8 & 15);
            let kind = (s >> 16 & 7) as usize;
            // The prefixes 0F and 66 are dealt with. AAM and AAD would take
            // more bits than there are.
            even[i] = (s & ODD == 0 || i == 0x0F || i == 0x66)
                && after < 2
                && kind != ADDR
                && (long || i & !1 != 0xD4);
            if even[i] {
                rm[i] = s & MODRM != 0;
                byte[i] = after == 1;
                imm[i] = s >> 20 & 3 == 1 || kind == JUMP;
            }
            let s = two[i];
            two_even[i] = s & ODD == 0 && s >> 12 & 15 == s >> 8 & 15;
            two_rm[i] = s & MODRM != 0;
            i += 1;
        }
        let mut imm = Set::new(&imm, 0xEF);
        let mut i = 0;
        while i < 32 {
            if i % 16 == 14 {
                imm.hi.0[i] |= 0x10;
            }
            if i % 16 == 8 || i % 16 == 9 {
                imm.lo.0[i] |= 0x10;
            }
            i += 1;
        }

        let mut two_base = [1; 16];
        two_base[8] |= (JUMP << 4) as u8;
        let mut lo = [DISP8 | DISP4; 16];
        lo[4] |= SIB | BASE;
        lo[12] |= SIB | BASE;
        lo[5] |= RIP;
        lo[13] |= RIP;
        let near = SIB | DISP8;
        let far = SIB | DISP4;
        let zero = SIB | RIP | BASE;
        let hi = [
            zero, zero, zero, zero, near, near, near, near, far, far, far, far, 0, 0, 0, 0,
        ];
        let mut step = [0; 16];
        let mut c = 0u8;
        while c < 16 {
            step[c as usize] = 1 + (c & SIB) + (c & DISP8) / DISP8;
            if c & DISP4 != 0 {
                step[c as usize] |= (DISP32 << 4) as u8;
            } else if c & RIP != 0 {
                step[c as usize] |= (ADDR << 4) as u8;
            }
            c += 1;
        }
        Tables {
            rm: Set::new(&rm, !0),
            byte: Set::new(&byte, !0),
            imm,
            even: Set::new(&even, !0),
            two_rm: Set::new(&two_rm, !0),
            two_even: Set::new(&two_even, !0),
            two_base: Bytes::twice(two_base),
            class: Set {
                lo: Bytes::twice(lo),
                hi: Bytes::twice(hi),
            },
            class_step: Bytes::twice(step),
            iota: Bytes::twice([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
            escape: Bytes::all(0x0F),
            opsize: Bytes::all(0x66),
            rex: Bytes::all(0x40),
            top4: Bytes::all(0xF0),
            rex_w: Bytes::all(0x48),
            mov: Bytes::all(0xB8),
            top5: Bytes::all(0xF8),
            low3: Bytes::all(7),
            five: Bytes::all(5),
            base: Bytes::all(BASE),
            call: Bytes::all((CALL << 4) as u8),
            immed: Bytes::all((IMMED << 4) as u8),
            two: Bytes::all(2),
            sixteen: Bytes::all(16),
            x70: Bytes::all(0x70),
            x80: Bytes::all(0x80),
            limit: Bytes::all(LONGEST),
            four: Bytes::all(4),
        }
    }

    /// Steps: bits 0 to 3 count main bytes, bits 4 to 6 are the kind of the
    /// operand that comes after them, or one byte before their end if bit 7 is
    /// set. From this value on, a step is odd: `layout` has to look at it.
    const ODD_STEP: u8 = 0xC0;
    /// Most main bytes in a step.
    const LONGEST: u8 = 14;

    /// What the parser finds out about `AHEAD` bytes and some more.
    #[repr(C, align(32))]
    struct Steps {
        /// Each byte as ModRM: the bytes it stands for, itself, a SIB byte and a
        /// short displacement, and the kind of a long one.
        rm: [u8; AHEAD + 64],
        /// Each byte as the opcode after 0F.
        two: [u8; AHEAD + 64],
        /// Each byte as the first of an instruction.
        one: [u8; AHEAD + 64],
        /// How far each step goes.
        len: [u8; AHEAD + 64],
    }

    impl Steps {
        const fn new() -> Self {
            Steps {
                rm: [0; AHEAD + 64],
                two: [0; AHEAD + 64],
                one: [0; AHEAD + 64],
                len: [0; AHEAD + 64],
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    fn get(v: &Bytes) -> __m256i {
        // SAFETY: 32 aligned bytes are read.
        unsafe { _mm256_load_si256(v.0.as_ptr().cast()) }
    }

    /// What the halves of bytes look up in a set.
    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    fn inside(s: &Set, lo: __m256i, hi: __m256i) -> __m256i {
        _mm256_and_si256(
            _mm256_shuffle_epi8(get(&s.lo), lo),
            _mm256_shuffle_epi8(get(&s.hi), hi),
        )
    }

    /// All ones where a byte is not in the set.
    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    fn outside(s: &Set, lo: __m256i, hi: __m256i) -> __m256i {
        _mm256_cmpeq_epi8(inside(s, lo, hi), _mm256_setzero_si256())
    }

    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    fn at(v: &[u8; AHEAD + 64], p: usize) -> __m256i {
        // SAFETY: as `p` is checked.
        unsafe { _mm256_loadu_si256(v[p..p + 32].as_ptr().cast()) }
    }

    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    fn put(v: &mut [u8; AHEAD + 64], p: usize, x: __m256i) {
        // SAFETY: as `p` is checked.
        unsafe { _mm256_storeu_si256(v[p..p + 32].as_mut_ptr().cast(), x) }
    }

    /// The low and high halves of bytes.
    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    fn halves(t: &Tables, x: __m256i) -> (__m256i, __m256i) {
        let low = get(&t.escape);
        (
            _mm256_and_si256(x, low),
            _mm256_and_si256(_mm256_srli_epi16::<4>(x), low),
        )
    }

    /// Joins steps without an operand with the one they lead to.
    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    fn join(t: &Tables, v: __m256i, after: __m256i) -> __m256i {
        // Where each step leads: to `v` or the 16 bytes after it. The shuffle
        // gives 0 for places with the top bit set.
        let to = _mm256_add_epi8(v, get(&t.iota));
        let then = _mm256_or_si256(
            _mm256_shuffle_epi8(v, _mm256_adds_epu8(to, get(&t.x70))),
            _mm256_shuffle_epi8(after, _mm256_sub_epi8(to, get(&t.sixteen))),
        );
        // The sum is over the limit if `v` has an operand, too.
        let bytes = _mm256_adds_epu8(_mm256_and_si256(then, get(&t.escape)), v);
        let fits = _mm256_cmpeq_epi8(_mm256_min_epu8(bytes, get(&t.limit)), bytes);
        _mm256_add_epi8(v, _mm256_and_si256(then, fits))
    }

    /// Finds the steps from each of the `n` bytes at `src`, for `n` a multiple
    /// of 32. With `RAW`, their lengths include the operand.
    ///
    /// This takes a few passes: in one, each vector would have to wait for
    /// all that is found out about it before, and little could run in
    /// parallel.
    ///
    /// # Safety
    /// `n + 65` bytes must be readable.
    #[inline]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn parse<const LONG: bool, const RAW: bool>(src: *const u8, n: usize, s: &mut Steps) {
        assert!(n <= AHEAD);
        let t = std::hint::black_box(&TABLES[LONG as usize]);
        let zero = _mm256_setzero_si256();
        // SAFETY: `p` is at most `n + 33`.
        let bytes = |p: usize| unsafe { _mm256_loadu_si256(src.add(p).cast()) };

        for p in (0..=n).step_by(32) {
            let (lo, hi) = halves(t, bytes(p));
            let class = inside(&t.class, lo, hi);
            let no_base =
                _mm256_cmpeq_epi8(_mm256_and_si256(bytes(p + 1), get(&t.low3)), get(&t.five));
            let far = _mm256_and_si256(_mm256_and_si256(class, no_base), get(&t.base));
            let step = _mm256_shuffle_epi8(get(&t.class_step), class);
            put(&mut s.rm, p, _mm256_add_epi8(step, far));
        }

        for p in (0..=n).step_by(32) {
            let (lo, hi) = halves(t, bytes(p));
            let rm = _mm256_andnot_si256(outside(&t.two_rm, lo, hi), at(&s.rm, p + 1));
            let step = _mm256_add_epi8(_mm256_shuffle_epi8(get(&t.two_base), hi), rm);
            let odd = outside(&t.two_even, lo, hi);
            put(&mut s.two, p, _mm256_or_si256(step, odd));
        }

        for p in (0..=n).step_by(32) {
            let x = bytes(p);
            let (lo, hi) = halves(t, x);
            let no_byte = outside(&t.byte, lo, hi);
            let imm = inside(&t.imm, lo, hi);
            let call = _mm256_and_si256(imm, get(&t.call));
            let no_imm = _mm256_cmpeq_epi8(_mm256_andnot_si256(get(&t.call), imm), zero);
            let immed = _mm256_andnot_si256(no_imm, get(&t.immed));
            let rm = _mm256_andnot_si256(outside(&t.rm, lo, hi), at(&s.rm, p + 1));
            // The top bit if there is a displacement and something after it.
            let tail = _mm256_andnot_si256(
                _mm256_and_si256(no_byte, no_imm),
                _mm256_and_si256(_mm256_add_epi8(rm, get(&t.x70)), get(&t.x80)),
            );
            let escape = _mm256_cmpeq_epi8(x, get(&t.escape));
            let two = _mm256_and_si256(escape, at(&s.two, p + 1));
            let bytes = _mm256_add_epi8(_mm256_add_epi8(get(&t.two), no_byte), rm);
            let kind = _mm256_add_epi8(_mm256_add_epi8(tail, call), immed);
            let step = _mm256_adds_epu8(_mm256_add_epi8(bytes, kind), two);
            let odd = outside(&t.even, lo, hi);
            put(&mut s.one, p, _mm256_or_si256(step, odd));
        }

        for p in (0..=n).step_by(32) {
            let x = bytes(p);
            let after = at(&s.one, p + 1);
            let mut v = at(&s.one, p);
            // An operand size prefix right in front of an immediate is odd.
            let small = _mm256_and_si256(
                _mm256_and_si256(_mm256_cmpeq_epi8(x, get(&t.opsize)), after),
                get(&t.immed),
            );
            let mut odd = _mm256_cmpeq_epi8(small, get(&t.immed));
            if LONG {
                // And so is a 64-bit immediate.
                let top5 = get(&t.top5);
                let wide = _mm256_cmpeq_epi8(_mm256_and_si256(x, top5), get(&t.rex_w));
                let mov = _mm256_cmpeq_epi8(_mm256_and_si256(bytes(p + 1), top5), get(&t.mov));
                odd = _mm256_or_si256(odd, _mm256_and_si256(wide, mov));
                let rex = _mm256_cmpeq_epi8(_mm256_and_si256(x, get(&t.top4)), get(&t.rex));
                v = _mm256_adds_epu8(v, _mm256_and_si256(rex, after));
            }
            put(&mut s.one, p, _mm256_or_si256(v, odd));
        }

        for p in (0..=n).step_by(32) {
            let v = join(t, at(&s.one, p), at(&s.one, p + 16));
            put(&mut s.one, p, v);
        }

        for p in (0..n).step_by(32) {
            let v = join(t, at(&s.one, p), at(&s.one, p + 16));
            let mut len = _mm256_and_si256(v, get(&t.escape));
            if RAW {
                let none = _mm256_cmpeq_epi8(_mm256_min_epu8(v, get(&t.escape)), v);
                len = _mm256_add_epi8(len, _mm256_andnot_si256(none, get(&t.four)));
            }
            // One less where a byte follows the operand.
            let v = _mm256_add_epi8(v, _mm256_cmpgt_epi8(zero, v));
            put(&mut s.one, p, v);
            put(&mut s.len, p, len);
        }
        put(&mut s.one, n, _mm256_cmpeq_epi8(zero, zero));
    }

    /// Bytes of operand by kind.
    static SIZE: [usize; 8] = [0, 4, 4, 4, 4, 4, 4, 4];

    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    pub(super) unsafe fn unfold<const LONG: bool>(
        u: &mut Unfold,
        from: usize,
        to: usize,
    ) -> Result<(), Error> {
        let mut steps = Steps::new();
        let (relative, start) = (u.relative, u.base);
        let mut op = from;
        loop {
            // A main byte makes at most five bytes.
            let n = ((to - op).saturating_sub(64) / 5).min(AHEAD) & !31;
            if n == 0 {
                break;
            }
            let base = u.look_ahead(n, op)?;
            // SAFETY: `PAST` bytes follow the `n`.
            unsafe { parse::<LONG, false>(base, n, &mut steps) };
            let mut ip = 0;
            loop {
                // SAFETY: a step from below `n` goes at most 14 bytes on.
                let (step, main) = unsafe {
                    debug_assert!(ip < n + 14);
                    (*steps.one.get_unchecked(ip), *steps.len.get_unchecked(ip))
                };
                if step >= ODD_STEP {
                    if ip >= n {
                        break;
                    }
                    // SAFETY: as below. `ip` is in the window.
                    unsafe {
                        u.cur[REST] = base.add(ip);
                        op += u.one::<LONG>(op);
                        ip = u.cur[REST] as usize - base as usize;
                    }
                    continue;
                }
                // SAFETY: each cursor was in its stream when these `n` main
                // bytes began, each of them takes at most four bytes from a
                // stream and SLACK bytes follow the last one. They make at most
                // five bytes each, and 64 are left after those.
                unsafe {
                    let from = base.add(ip);
                    let to = u.out.as_mut_ptr().add(op);
                    store(to, load::<[u8; 16]>(from));
                    let at = (step & 15) as usize;
                    let k = (step >> 4 & 7) as usize;
                    let c = u.cur[k];
                    let size = SIZE[k];
                    u.cur[k] = c.add(size);
                    op += main as usize + size;
                    let v = u32::from_be(load(c)).wrapping_sub(((op - start) & relative[k]) as u32);
                    store(to.add(at), v.to_le());
                    store(to.add(at + 4), load::<u8>(from.add(at)));
                }
                ip += main as usize;
            }
            u.skip(ip);
        }
        u.run::<LONG>(op, to)
    }

    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    pub(super) unsafe fn fold<const LONG: bool>(e: &mut Fold, from: usize, to: usize) {
        let mut steps = Steps::new();
        let (relative, start) = (e.relative, e.base);
        let mut p = from;
        loop {
            let n = (to - p).saturating_sub(96).min(AHEAD) & !31;
            if n == 0 {
                break;
            }
            // SAFETY: 96 bytes follow the `n`.
            unsafe { parse::<LONG, true>(e.raw.as_ptr().add(p), n, &mut steps) };
            let base = p;
            while p - base < n {
                let step = steps.one[p - base];
                if step >= ODD_STEP {
                    // SAFETY: 96 bytes are left.
                    p += unsafe { e.one::<LONG>(p) };
                    continue;
                }
                let at = (step & 15) as usize;
                let kind = (step >> 4 & 7) as usize;
                let main = at + (step >> 7) as usize;
                // SAFETY: 96 bytes are left, and the main stream is no longer
                // than what it was made from. Each operand comes from five
                // bytes.
                unsafe {
                    let from = e.raw.as_ptr().add(p);
                    let to = e.main.as_mut_ptr().add(e.mp);
                    store(to, load::<[u8; 16]>(from));
                    let v = u32::from_le(load(from.add(at)));
                    store(to.add(at), load::<u8>(from.add(at + 4)));
                    p += steps.len[p - base] as usize;
                    let near = is_near(v);
                    let next = (p - start) & relative[kind];
                    e.put(kind, kept(v.wrapping_add(next as u32), near));
                    e.mp += main;
                }
            }
            e.flush();
        }
        e.run::<LONG>(p, to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    /// A fast and a plain encoder and decoder.
    struct Both {
        e: [Encoder; 2],
        d: [Decoder; 2],
    }

    impl Both {
        fn new() -> Self {
            Both {
                e: [Encoder::new(), Encoder::new().plain()],
                d: [Decoder::default(), Decoder::default().plain()],
            }
        }

        /// Filters `raw` with code in `runs`. Returns the side information and
        /// the filtered block.
        fn filter(&mut self, raw: &[u8], runs: &[Run]) -> Option<(Vec<u8>, Vec<u8>)> {
            self.filter_as(raw, runs, false)
        }

        /// The same with all jumps stored as far ones if `far` says so.
        fn filter_as(&mut self, raw: &[u8], runs: &[Run], far: bool) -> Option<(Vec<u8>, Vec<u8>)> {
            let [a, b] = self.e.each_mut().map(|e| {
                e.runs = runs.to_vec();
                let mut info = Vec::new();
                e.apply(raw, &mut info, far)?;
                let x = e.buf[e.at.clone()].to_vec();
                Some((info, x))
            });
            assert!(a == b, "fast and plain encoders differ");
            a
        }

        fn restore(&mut self, info: &[u8], x: &[u8], n: usize) -> Option<Vec<u8>> {
            let [a, b] = self.d.each_mut().map(|d| {
                d.begin(info, n).ok()?;
                // What was there does not matter.
                let mut out = vec![0xA5; n];
                let to = d.filtered(&mut out);
                // Bytes past the end must not matter.
                let k = x.len().min(to.len());
                to[..k].copy_from_slice(&x[..k]);
                to[k..].fill(0);
                d.inverse(&mut out).ok()?;
                Some(out)
            });
            assert!(a == b, "fast and plain decoders differ");
            a
        }

        fn round_trip(&mut self, raw: &[u8], runs: &[Run]) {
            for far in [false, true] {
                let Some((info, x)) = self.filter_as(raw, runs, far) else {
                    continue;
                };
                assert_eq!(self.d[0].begin(&info, raw.len()), Ok(info.len()));
                let mut out = vec![0; raw.len()];
                assert_eq!(self.d[0].filtered(&mut out).len(), x.len());
                let out = self.restore(&info, &x, raw.len());
                assert!(out.as_deref() == Some(raw), "{} bytes", raw.len());
            }
        }
    }

    fn whole(n: usize, kind: Kind) -> [Run; 1] {
        [Run {
            from: 0,
            to: n,
            kind,
            base: 0,
        }]
    }

    const CODE: [Kind; 3] = [Kind::X86, Kind::X64, Kind::Unlinked];
    const TABLES: [Kind; 3] = [Kind::Relocations, Kind::Pairs, Kind::Unwind];

    /// Any kind, x86 code more often than others.
    fn any_kind(r: &mut Rng) -> Kind {
        match r.below(5) {
            3 => TABLES[r.below(3) as usize],
            4 => Kind::Arm64,
            i => CODE[i as usize],
        }
    }

    /// Random bytes, or mostly ones that start operands or say what they are.
    fn bytes(r: &mut Rng, n: usize, random: bool) -> Vec<u8> {
        let hot =
            b"\xE8\xE9\x0F\x84\x8F\x48\x4C\x8B\x05\x0D\x3D\x04\x25\x84\x24\x81\xC7\xB8\xF7\xF6\
            \x66\x68\xC5\xC4\x62\xF1\xA1\x9A\xFF\x00\x80\x38\x3A\x77\x40\xD4\xC8\x69";
        let one = |_| match r.below(4) {
            0 => r.next() as u8,
            _ if random => r.next() as u8,
            _ => hot[r.below(hot.len() as u32) as usize],
        };
        (0..n).map(one).collect()
    }

    /// Something like what a compiler makes: 64-bit code or not, linked or not.
    fn code(r: &mut Rng, n: usize, kind: Kind) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::new();
        while v.len() < n {
            let at = v.len() as u32;
            let [a, b, c] = [r.below(0x40) as u8, r.below(8) as u8, r.below(8) as u8];
            let mut op = |rex: u8, bytes: &[u8]| {
                if kind.long() {
                    v.push(rex);
                }
                v.extend_from_slice(bytes);
            };
            match r.below(16) {
                0 | 1 => {
                    // One of a few functions.
                    let to = 0x1000 * r.below(50);
                    let far = to.wrapping_sub(at + 5);
                    v.push(0xE8);
                    let linked = kind != Kind::Unlinked;
                    v.extend_from_slice(&(if linked { far } else { 0 }).to_le_bytes());
                }
                2 => {
                    v.extend_from_slice(&[0x0F, 0x84 | b]);
                    v.extend_from_slice(&(r.below(0x4000)).to_le_bytes());
                }
                3 => v.extend_from_slice(&[0x74 | b & 1, a]),
                4 => v.extend_from_slice(&[0xE9, a, b, 0, 0]),
                5 | 6 => op(0x48, &[0x8B, 5 | b << 3, a, b, c, 0]),
                7 | 8 => op(0x48, &[0x89, 0x45 | b << 3, a]),
                9 => op(0x4C, &[0x8D, 0x84 | b << 3, 0x24, a, b, 0, 0]),
                10 => op(0x48, &[0x83, 0xC0 | c, a]),
                11 => op(0x44, &[0x89, 0xC0 | a]),
                12 => op(0x48, &[0x85, 0xC0 | b << 3 | b]),
                13 => v.extend_from_slice(&[0xC7, 0x45, a, b, 0, 0, 0]),
                14 => v.extend_from_slice(&[0x55, 0x53]),
                _ => v.extend_from_slice(&[0x5B, 0x5D, 0xC3]),
            }
        }
        v.truncate(n);
        v
    }

    /// Something like a table that a linker makes.
    fn table(r: &mut Rng, n: usize, kind: Kind) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::new();
        let mut put = |numbers: &[u32]| {
            v.extend(numbers.iter().flat_map(|x| x.to_le_bytes()));
            v.len() as u32
        };
        let (mut place, mut function, mut handler) = (0x40_0000, 0x90_0000, 0x5_0000);
        let (mut p, mut shared) = (0, None);
        while (p as usize) < n {
            place += 8 * (1 + r.below(3));
            let size = 1 + r.below(200);
            match kind {
                Kind::Relocations => p = put(&[place, 0, 8, 0, 0x1000 + 16 * r.below(1000), 0]),
                Kind::Pairs => p = put(&[function, place]),
                _ if shared.is_none() || r.below(50) == 0 => {
                    shared = Some(p);
                    p = put(&[20, 0, 0x0052_7A01, 0x0110_7801, 0x0807_0C1B, 0x0000_0190]);
                }
                _ => {
                    // Some have an exception table.
                    let to = u32::wrapping_sub(handler, p + 17);
                    let more = [
                        [0x100E_4100, 0x0D43_0286, 0x0000_0006],
                        [4 | to << 8, to >> 24 | 0x0E41_0000, 0x0000_0010],
                    ][r.below(2) as usize];
                    let more = &more[..2 + r.below(2) as usize];
                    handler += (more[0] as u8 as u32) * r.below(20);
                    let to = function.wrapping_sub(p + 8);
                    let len = 12 + 4 * more.len() as u32;
                    put(&[len, p + 4 - shared.unwrap(), to, size]);
                    p = put(more);
                }
            }
            function += size.next_multiple_of(16);
        }
        v.truncate(n);
        v
    }

    /// Something like ARM64 code. Before linking, distances are 0.
    fn arm_code(r: &mut Rng, n: usize, linked: bool) -> Vec<u8> {
        let one = |at: u32| {
            let way = |to: u32, at: u32| if linked { to.wrapping_sub(at) } else { 0 };
            let word = match r.below(12) {
                0 => 0x9400_0000 | way(0x400 * r.below(50), at) & 0x03FF_FFFF,
                1 => {
                    let page = way(100 + r.below(8), at >> 10) & 0x1F_FFFF;
                    0x9000_0000 | (page & 3) << 29 | (page >> 2) << 5 | r.below(4)
                }
                2 | 3 => 0x9100_0000 | (r.below(4) * 0x0010_0021),
                4 => 0x5400_0000 | r.below(64) << 5,
                5 | 6 => 0xAA00_03E0 | r.below(8) << 16 | r.below(8),
                7 => 0xA9BF_7BFD,
                _ => 0xF940_0000 | (r.below(8) * 0x0000_0821),
            };
            word.to_le_bytes()
        };
        (0..n.div_ceil(4) as u32).flat_map(one).take(n).collect()
    }

    fn sample(r: &mut Rng, n: usize, kind: Kind) -> Vec<u8> {
        match kind {
            Kind::Arm64 => arm_code(r, n, true),
            _ if kind.is_x86() => code(r, n, kind),
            _ => table(r, n, kind),
        }
    }

    #[test]
    fn layouts() {
        // Bytes, then those before the displacement, those that stay and all
        // of them, the kind of displacement and the size of the immediate.
        type Case = (&'static [u8], [usize; 3], usize, usize);
        let both: [Case; 25] = [
            (b"\x90", [1, 1, 1], NONE, 0),
            (b"\xF3\xC3", [1, 1, 1], NONE, 0),
            (b"\x8B\x45\xF8", [2, 3, 3], NONE, 0),
            (b"\x8B\x05....", [2, 2, 6], ADDR, 0),
            (b"\x8B\x80....", [2, 2, 6], DISP32, 0),
            (b"\x8B\x84\x24....", [3, 3, 7], DISP32, 0),
            (b"\x8B\x04\x25....", [3, 3, 7], DISP32, 0),
            (b"\x8B\x04\x24", [3, 3, 3], NONE, 0),
            (b"\x80\x3D....\0", [2, 3, 7], ADDR, 0),
            (b"\xC7\x05....====", [2, 2, 10], ADDR, 4),
            (b"\x69\x84\x24....====", [3, 3, 11], DISP32, 4),
            (b"\xB8====", [1, 1, 5], NONE, 4),
            (b"\x66\xB8==", [2, 4, 4], NONE, 0),
            (b"\x66\xC7\x05....==", [3, 5, 9], ADDR, 0),
            (b"\x66\x90", [1, 1, 1], NONE, 0),
            (b"\xF7\xC1====", [2, 2, 6], NONE, 4),
            (b"\xF7\xD9", [2, 2, 2], NONE, 0),
            (b"\xF6\x05....\x01", [2, 3, 7], ADDR, 0),
            (b"\xE8....", [1, 1, 5], CALL, 0),
            (b"\xE9....", [1, 1, 5], JUMP, 0),
            (b"\x0F\x8F....", [2, 2, 6], JUMP, 0),
            (b"\x0F\x1F\x84\x00....", [4, 4, 8], DISP32, 0),
            (b"\x0F\x3A\x0F\x05....\x08", [4, 5, 9], ADDR, 0),
            (b"\xC5\xF8\x77", [3, 3, 3], NONE, 0),
            (b"\x62\xF1\x7D\x48\x6F\x05....", [6, 6, 10], ADDR, 0),
        ];
        let long: [Case; 7] = [
            (b"\x48\x8B\x05....", [3, 3, 7], ADDR, 0),
            (b"\x49\xB8========", [2, 2, 10], NONE, 8),
            (b"\x41\xB8====", [2, 2, 6], NONE, 4),
            (b"\x48\xA1........", [2, 10, 10], NONE, 0),
            (b"\x48\x66\x90", [2, 2, 2], NONE, 0),
            (b"\xC5\x7D\x6F\x05....", [4, 4, 8], ADDR, 0),
            (b"\xC4\xE3\x7D\x0F\xC1\x08", [5, 6, 6], NONE, 0),
        ];
        let short: [Case; 7] = [
            (b"\x48\x8B\x05....", [1, 1, 1], NONE, 0),
            (b"\xA1....", [1, 1, 5], ADDR, 0),
            (b"\x9A......", [1, 7, 7], NONE, 0),
            (b"\xC5\x45\xF8", [2, 3, 3], NONE, 0),
            (b"\x62\x05....", [2, 2, 6], ADDR, 0),
            (b"\x82\xC0\x01", [2, 3, 3], NONE, 0),
            (b"\xD4\x0A", [1, 2, 2], NONE, 0),
        ];
        let check = |cases: &[Case], mode: bool| {
            for (bytes, sizes, disp, imm) in cases {
                let mut w = [0; 8];
                let k = bytes.len().min(8);
                w[..k].copy_from_slice(&bytes[..k]);
                let p = Parts::new(layout(u64::from_le_bytes(w), mode));
                let got = ([p.head, p.main, p.raw], p.disp, 4 * p.imm as usize);
                // The head has no meaning without a displacement.
                let mut want = (*sizes, *disp, *imm);
                if p.disp == NONE {
                    want.0[0] = p.head;
                }
                assert_eq!(got, want, "{bytes:02X?} {mode}");
            }
        };
        check(&both, false);
        check(&both, true);
        check(&long, true);
        check(&short, false);
    }

    /// One of each kind of operand, taken apart by hand.
    #[test]
    fn known_block() {
        let mut raw = vec![0x90; UNIT];
        raw.extend_from_slice(b"\xE8\x00\x01\x00\x00"); // to 0x1105
        raw.extend_from_slice(b"\x48\x8B\x05\xF4\xFF\x00\x00"); // 0x11000
        raw.extend_from_slice(b"\xC7\x83\x10\x20\x00\x00\x78\x56\x34\x12");
        raw.extend_from_slice(b"\x48\xB8\x01\x02\x03\x04\x05\x06\x07\x08");
        raw.extend_from_slice(b"\x0F\x84\x10\x00\x00\x00"); // to 0x1036
        raw.extend_from_slice(b"\xE9\xD5\xFF\x0F\x00"); // to 0x101000
        raw.extend_from_slice(b"\xEB\x01\xE9\xEC\xFF\xFF\xFF"); // to 0x101E
        raw.extend_from_slice(&[0xCC; 40]);
        let run = Run {
            from: UNIT,
            to: raw.len(),
            kind: Kind::X64,
            base: 0x800,
        };
        let (info, x) = Both::new().filter(&raw, &[run]).unwrap();
        assert_eq!(info, b"\x01\x01\x01\x01\x01\x01\x03\x01\x01\x09\x80\x10");
        let mut want = Vec::new();
        want.extend_from_slice(b"\x08\x07\x06\x05\x04\x03\x02\x01");
        want.extend_from_slice(b"\x12\x34\x56\x78");
        want.extend_from_slice(b"\x00\x00\x20\x10");
        want.extend_from_slice(b"\x00\x01\x08\x00");
        want.extend_from_slice(b"\x00\x00\x09\x05");
        want.extend_from_slice(b"\x00\x10\x08\x00");
        // 0x836 from 0, far away, 0x81E from 0x836.
        want.extend_from_slice(b"\x87\xB6\xFF\xFE\x7F\x68");
        want.extend_from_slice(&[0x90; UNIT]);
        want.extend_from_slice(b"\xE8\x48\x8B\x05\xC7\x83\x48\xB8\x0F\x84\xE9\xEB\x01\xE9");
        want.extend_from_slice(&[0xCC; 40]);
        assert_eq!(x, want);
        Both::new().round_trip(&raw, &[run]);
    }

    /// Tables with a few bytes more in front and at the end.
    #[test]
    fn known_tables() {
        let check = |kind: Kind, before: &[u32], after: &[u32]| {
            let bytes = |numbers: &[u32]| -> Vec<u8> {
                let numbers = numbers.iter().flat_map(|x| x.to_le_bytes());
                b"abc".iter().copied().chain(numbers).collect()
            };
            let raw = bytes(before);
            let mut run = whole(raw.len(), kind);
            run[0].base = 3;
            let (info, x) = Both::new().filter(&raw, &run).unwrap();
            assert_eq!(info[..9], [0, 0, 0, 0, 0, 0, 0, 1, 0]);
            assert_eq!(
                info[9..],
                [1 << 3 | (3 + kind as u8 - Kind::Relocations as u8), 3]
            );
            assert_eq!(x, bytes(after), "{kind:?}");
            Both::new().round_trip(&raw, &run);
        };
        check(
            Kind::Relocations,
            &[0x1000, 0, 8, 0, 0x55, 0, 0x1008, 0, 6, 9, 0x44, 1, 0xF00, 7],
            &[0x1000, 0, 8, 0, 8, 0, 6, 9, 0x55, 0, 0x44, 1, 0xF00, 7],
        );
        check(
            Kind::Pairs,
            &[0x1000, 0x700, 0x1010, 0x720, 0x1011, 0x710, 5],
            &[0x1000, 0x700, 0x10, 0x20, 1, 0xFFFF_FFF0, 5],
        );
        // One shared entry, a function at 1000 with a size of 32, one at 1040 with
        // an exception table at 500, an entry that is too short, and one that is
        // too long.
        let shared = [16, 0, 1, 2, 3];
        let one = [16, 24, 1000 - 28, 32, 0x0403_0200];
        let two = [20, 44, 1040 - 48, 8, 4 | (500 - 57) << 8, 0xABCD_EF00];
        let rest = [4, 50, 16, 80, 6, 7];
        check(
            Kind::Unwind,
            &[&shared[..], &one, &two, &rest].concat(),
            &[
                &shared[..],
                &[16, 1, 1000, 32, 0x0403_0200],
                &[20, 1, 1040 - 1032, 8, 4 | 500 << 8, 0xABCD_EF00],
                &rest,
            ]
            .concat(),
        );
    }

    /// Numbers that mean something special to [`unwind`] are restored, too.
    #[test]
    fn shared_entries() {
        let mut both = Both::new();
        for first in [0, 4, 24, u32::MAX, 23, 25, 26] {
            for second in (0..100).chain([u32::MAX - 20, u32::MAX]) {
                let raw: Vec<u8> = [20, first, 5, 6, 7, 8, 20, second, 5, 6, 4, 8]
                    .iter()
                    .flat_map(|x| x.to_le_bytes())
                    .collect();
                both.round_trip(&raw, &whole(raw.len(), Kind::Unwind));
            }
        }
    }

    #[test]
    fn known_arm64_code() {
        let bytes = |words: &[u32]| -> Vec<u8> {
            let words = words.iter().flat_map(|x| x.to_le_bytes());
            std::iter::repeat_n(7, UNIT)
                .chain(words)
                .chain(*b"end")
                .collect()
        };
        // Two calls of the start of the block, a call far ahead, an address one
        // page behind and one on page 6, a jump and a load.
        let raw = bytes(&[
            0x97FF_FC00,
            0x97FF_FBFF,
            0x95FF_FFFF,
            0xF0FF_FFE1,
            0xB000_0022,
            0x1400_0001,
            0xF940_0021,
        ]);
        let run = Run {
            from: UNIT,
            to: raw.len(),
            kind: Kind::Arm64,
            base: UNIT - 8,
        };
        let (info, x) = Both::new().filter(&raw, &[run]).unwrap();
        assert_eq!(info, [0, 0, 0, 0, 0, 0, 0, 1, 1, 1 << 3 | 6, 8]);
        // They are 2 and 3 words after the base, and all on its page.
        let want = bytes(&[
            0x97FF_FC02,
            0x97FF_FC02,
            0x9600_0003,
            0xF0FF_FFE1,
            0xB000_0022,
            0x1400_0001,
            0xF940_0021,
        ]);
        assert!(x == want);
        Both::new().round_trip(&raw, &[run]);
        // Five pages after the base.
        let mut far = vec![7; 6 * UNIT - 8];
        far.extend_from_slice(&raw[UNIT - 8..]);
        let run = Run {
            from: 6 * UNIT,
            to: far.len(),
            base: UNIT,
            ..run
        };
        let (_, x) = Both::new().filter(&far, &[run]).unwrap();
        let word = |i: usize| {
            let at = 6 * UNIT + 4 * i;
            u32::from_le_bytes(x[at..at + 4].try_into().unwrap())
        };
        assert_eq!(word(0), 0x9400_1000);
        assert_eq!(word(3), 0x9000_0021, "page 4");
        assert_eq!(word(4), 0xD000_0042, "page 10");
        Both::new().round_trip(&far, &[run]);
    }

    #[test]
    fn every_small_length() {
        let mut both = Both::new();
        let mut r = Rng::new(1);
        for n in 1..700 {
            for kind in CODE {
                let random = r.below(2) == 0;
                both.round_trip(&bytes(&mut r, n, random), &whole(n, kind));
                both.round_trip(&code(&mut r, n, kind), &whole(n, kind));
            }
            let linked = r.below(2) == 0;
            both.round_trip(&arm_code(&mut r, n, linked), &whole(n, Kind::Arm64));
            for kind in TABLES {
                let mut run = whole(n, kind);
                both.round_trip(&table(&mut r, n, kind), &run);
                run[0].base = r.below(kind.first().unwrap() as u32) as usize;
                both.round_trip(&bytes(&mut r, n, true), &run);
            }
        }
    }

    #[test]
    fn random_runs() {
        let mut both = Both::new();
        let mut r = Rng::new(2);
        for round in 0..300 {
            let n = r.below(1 << (6 + round % 12)) as usize;
            let kind = any_kind(&mut r);
            let raw = match r.below(3) {
                0 => sample(&mut r, n, kind),
                k => bytes(&mut r, n, k == 1),
            };
            let mut runs = Vec::new();
            let mut at = 0;
            loop {
                let from = at + r.below(3) as usize * UNIT;
                at = from + (1 + r.below(4) as usize) * UNIT;
                if from >= n {
                    break;
                }
                let kind = any_kind(&mut r);
                let base = match kind.first() {
                    None => r.below(from as u32 + 1) as usize,
                    Some(size) => from + r.below(size as u32) as usize,
                };
                runs.push(Run {
                    from,
                    to: at.min(n),
                    kind,
                    base,
                });
            }
            both.round_trip(&raw, &runs);
        }
    }

    /// Whatever the decoder is given, it may only fail.
    #[test]
    fn hostile_blocks() {
        let mut both = Both::new();
        let mut r = Rng::new(3);
        let mut fine = 0;
        for round in 0..3000 {
            let n = 1 + r.below(5 * UNIT as u32) as usize;
            let kind = any_kind(&mut r);
            let raw = match round % 3 {
                0 => sample(&mut r, n, kind),
                k => bytes(&mut r, n, k == 1),
            };
            let far = r.below(4) == 0;
            let Some((mut info, mut x)) = both.filter_as(&raw, &whole(n, kind), far) else {
                continue;
            };
            for _ in 0..r.below(4) {
                match r.below(4) {
                    0 => {
                        let i = r.below(info.len() as u32) as usize;
                        info[i] = r.next() as u8;
                    }
                    1 => {
                        let i = r.below(info.len() as u32) as usize;
                        info[i] = info[i].wrapping_add(1 + 254 * r.below(2) as u8);
                    }
                    2 if !x.is_empty() => {
                        let i = r.below(x.len() as u32) as usize;
                        x[i] = r.next() as u8;
                    }
                    _ => {
                        info.truncate(r.below(info.len() as u32 + 1) as usize);
                        info.extend((0..r.below(20)).map(|_| r.next() as u8 >> r.below(8)));
                    }
                }
                if info.is_empty() {
                    break;
                }
            }
            fine += both.restore(&info, &x, n).is_some() as u32;
        }
        assert!((300..2700).contains(&fine), "{fine}");
        // One stream as long as it may be, and the same byte all over.
        let n = 16 * UNIT;
        for (s, units) in (0..STREAMS).map(|s| (s, true)).chain([(FARS, false)]) {
            for kind in CODE {
                let mut counts = [0; STREAMS];
                counts[s] = n / [16, 8, 8, 8, 8, 16, 8][s];
                if !units {
                    counts[s] = n / 8;
                } else if s == FARS {
                    // These take room that only jumps can leave.
                    counts[JUMPS] = n / 8;
                }
                let mut info = Vec::new();
                for c in counts {
                    varint::put(&mut info, c as u64);
                }
                info.extend_from_slice(&[1, 0]);
                varint::put(&mut info, 16 << 3 | kind as u64);
                info.push(0);
                assert_eq!(both.d[0].begin(&info, n), Ok(info.len()));
                // One more is too many.
                let mut more = Vec::new();
                counts[s] += 1;
                for c in counts {
                    varint::put(&mut more, c as u64);
                }
                more.extend_from_slice(&info[info.len() - 5..]);
                assert_eq!(both.d[0].begin(&more, n), Err(Error::Corrupt));
                for byte in [0, 0x48, 0x81, 0xE8, 0xE9, 0xFF] {
                    both.restore(&info, &vec![byte; 2 * n], n);
                }
            }
        }
    }

    /// The size at the default level without the filter.
    fn packed(b: &[u8]) -> usize {
        let mut out = Vec::new();
        let mut coder = crate::Coder::new(crate::DEFAULT_LEVEL);
        coder.encode(&mut out, b, b.len()).expect("shrinks");
        out.len()
    }

    /// Runs `forward` and checks that the decoder agrees.
    fn forward(raw: &[u8]) -> Option<(Vec<Run>, Vec<u8>)> {
        let mut e = Encoder::new();
        let mut info = Vec::new();
        let x = e.forward(raw, &mut info)?.to_vec();
        assert!(Both::new().restore(&info, &x, raw.len()).as_deref() == Some(raw));
        Some((e.runs, x))
    }

    #[test]
    fn finds_code() {
        let mut r = Rng::new(4);
        for kind in CODE {
            // A program with other data around its code, and another one.
            let mut raw = bytes(&mut r, 3 * UNIT, true);
            raw.extend_from_slice(b"\x7FELF\x02\x01\x01\0");
            raw.resize(5 * UNIT, 0);
            let one = code(&mut r, 20 * UNIT, kind);
            raw.extend_from_slice(&one);
            raw.extend_from_slice(include_str!("filter.rs").as_bytes());
            raw.resize(raw.len().next_multiple_of(UNIT), b'\n');
            raw.extend_from_slice(b"\x7FELF\x02\x01\x01\0");
            raw.resize(raw.len() + UNIT - 8, 0);
            let second = raw.len();
            raw.extend_from_slice(&one);
            let (runs, x) = forward(&raw).unwrap();
            let run = |from: usize, base: usize| Run {
                from,
                to: from + 20 * UNIT,
                kind,
                base,
            };
            let want = [run(5 * UNIT, 3 * UNIT), run(second, second - UNIT)];
            assert_eq!(runs, want);
            assert!(x.len() < raw.len());
        }
    }

    /// The search leaves out units of large blocks, but not the one where a
    /// program starts.
    #[test]
    fn finds_code_in_large_blocks() {
        let mut r = Rng::new(9);
        let part = code(&mut r, 9 * UNIT, Kind::X64);
        for lead in 256..260 {
            let mut raw = bytes(&mut r, lead * UNIT, true);
            raw.extend_from_slice(&part);
            raw.extend_from_slice(&bytes(&mut r, lead * UNIT, true));
            let (runs, _) = forward(&raw).unwrap();
            let run = Run {
                from: lead * UNIT,
                to: (lead + 9) * UNIT,
                kind: Kind::X64,
                base: 0,
            };
            assert_eq!(runs, [run]);
        }
    }

    #[test]
    fn finds_arm64_code() {
        let mut r = Rng::new(8);
        let mut raw = bytes(&mut r, 3 * UNIT, true);
        raw.extend_from_slice(b"\x7FELF\x02\x01\x01\0");
        raw.resize(5 * UNIT, 0);
        raw.extend_from_slice(&arm_code(&mut r, 20 * UNIT, true));
        raw.extend_from_slice(&bytes(&mut r, 100, true));
        let (runs, x) = forward(&raw).unwrap();
        let run = Run {
            from: 5 * UNIT,
            to: 25 * UNIT,
            kind: Kind::Arm64,
            base: 3 * UNIT,
        };
        assert_eq!(runs, [run]);
        assert!(packed(&x) < packed(&raw));
        // Before linking there is nothing to gain.
        assert!(forward(&arm_code(&mut r, 20 * UNIT, false)).is_none());
    }

    #[test]
    fn finds_tables() {
        let mut r = Rng::new(7);
        for skip in (0..24).step_by(4) {
            for kind in TABLES {
                let skip = skip % kind.first().unwrap();
                let mut raw = bytes(&mut r, UNIT + skip, true);
                raw.extend_from_slice(&table(&mut r, 80_000, kind));
                let end = raw.len();
                raw.extend_from_slice(&bytes(&mut r, UNIT, true));
                let (runs, x) = forward(&raw).unwrap();
                assert_eq!(runs.len(), 1, "{kind:?}");
                assert_eq!((runs[0].from, runs[0].kind), (UNIT, kind));
                let first = if kind == Kind::Pairs { 0 } else { skip };
                assert_eq!(runs[0].base, UNIT + first);
                assert!(runs[0].to > end - UNIT && runs[0].to < end + UNIT);
                let (before, after) = (packed(&raw), packed(&x));
                assert!(5 * after < 4 * before, "{kind:?} {before} to {after}");
            }
        }
    }

    #[test]
    fn leaves_other_data_alone() {
        let mut r = Rng::new(5);
        let n = 64 * UNIT;
        let text = include_str!("filter.rs");
        let words = |f: fn(u32) -> u32| -> Vec<u8> {
            (0..n as u32 / 4).flat_map(|i| f(i).to_le_bytes()).collect()
        };
        let cases: [Vec<u8>; 10] = [
            vec![],
            vec![0; n],
            vec![0xFF; n],
            vec![0x0F; n],
            bytes(&mut r, n, true),
            text.as_bytes().to_vec(),
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            words(|i| i % 7),
            words(|i| 0x0040_1000 + 16 * (i % 5)),
            words(|i| (i as f32).sin().to_bits()),
        ];
        for (i, raw) in cases.iter().enumerate() {
            assert!(forward(raw).is_none(), "case {i}");
        }
    }

    /// This very program is a sample of real code.
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[test]
    fn helps_with_real_code() {
        let raw = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let raw = &raw[..raw.len().min(1 << 22)];
        let (runs, x) = forward(raw).unwrap();
        assert!(runs.iter().any(|r| r.kind == Kind::X64), "{runs:?}");
        assert!(!runs.iter().any(|r| r.kind == Kind::X86), "{runs:?}");
        let (before, after) = (packed(raw), packed(&x));
        assert!(after < before - before / 20, "{before} to {after}");
    }

    #[test]
    fn keeps_its_buffers() {
        let mut r = Rng::new(6);
        let (mut e, mut d) = (Encoder::new(), Decoder::default());
        let mut seen = None;
        for i in 0..12 {
            let n = 40 * UNIT - i * 1000;
            let kind = any_kind(&mut r);
            // As many runs as there can be, or one.
            let mut raw = sample(&mut r, n, kind);
            if i % 2 == 0 {
                raw = bytes(&mut r, n, true);
                for unit in raw.chunks_mut(2 * UNIT) {
                    let k = unit.len().min(UNIT);
                    unit[..k].copy_from_slice(&sample(&mut r, k, kind));
                }
            }
            let mut info = Vec::with_capacity(1000);
            let x = e.forward(&raw, &mut info).unwrap();
            d.begin(&info, n).unwrap();
            let mut out = vec![0; n];
            d.filtered(&mut out).copy_from_slice(x);
            d.inverse(&mut out).unwrap();
            assert!(out == raw);
            let now = (
                [e.buf.as_ptr(), e.windows.as_ptr(), e.pages.as_ptr()],
                [e.places.as_ptr(), d.ops.as_ptr()],
                [e.runs.as_ptr(), d.runs.as_ptr()],
            );
            assert_eq!(*seen.get_or_insert(now), now);
        }
    }
}
