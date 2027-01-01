//! Level 1: greedy matches up to 64 KiB back, written as they are found.
//!
//! At this speed nearly all the time goes to one branch per sequence that no
//! CPU can foresee, the one that ends the search, and to the loads that lead
//! from there to the end of the next search. So the search is a loop of few
//! instructions with that one exit, and what follows it has no branches but
//! ones that are rarely taken.
//!
//! Positions count from a base that moves along with the search. They fit 16
//! bits, which keeps the table within the first-level cache, and a table entry
//! says where its candidate is with nothing to work out.

use crate::lz::*;
use crate::parse::Bytes;
use crate::{huff, varint};

/// The table has `1 << LOG` entries.
const LOG: u32 = 14;
/// Inputs of up to `SHORT` bytes use only `1 << SHORT_LOG` of them. Clearing
/// all would take longer than the rest.
const SHORT_LOG: u32 = 11;
const SHORT: usize = 1 << 12;
/// The fast search stops this far before the end of the input, because it
/// reads past the position it is at.
const PAST: usize = 72;
/// The base moves when positions reach this. Those that are looked at from
/// just below it still fit 16 bits.
const LIMIT: isize = (1 << 16) - PAST as isize;
/// The base moves in steps of this. Longer steps take less time, but leave
/// less text in reach.
const STEP: isize = 1 << 14;
/// The first position looked at. The table starts out filled with the one
/// before it, so every candidate has eight bytes in front of it.
const FIRST: isize = 9;
/// The places in 32 bytes where a match of four fits.
const WINDOW: u32 = 29;
/// A match at the last offset is preferred to one that starts up to this many
/// bytes earlier: it takes no offset, and it is known without a lookup.
const LEAD: isize = 2;
/// Input bytes after which a chunk ends. The last search may go on for a
/// window more, so a chunk's literals stay below their limit.
const STOP: usize = MAX_LITS - 64;
/// Bytes that a copy may write past the end of the literals.
const SLACK: usize = 32;

/// Lengths from these on take a length byte.
const LL: usize = LL_MORE as usize;
const ML: usize = ML_MORE as usize + MIN_MATCH;

/// Hashes seven bytes and a bit of the next. With fewer there would be more
/// matches, but short ones that save little and take as long as any.
#[inline(always)]
fn hash<const BITS: u32>(v: u64) -> usize {
    (v.wrapping_mul(0x9E37_79B1_85EB_CA87 << 7) >> (64 - BITS)) as usize
}

/// The last position with each hash. Aligned because moving the base goes
/// through all of it with vectors, which are slow across cache lines.
#[repr(align(64))]
struct Table([u16; 1 << LOG]);

/// Compresses blocks. Keep one per thread to reuse its buffers.
pub(crate) struct Encoder {
    table: Box<Table>,
    chunk: Chunk,
    fast_x86: bool,
}

/// The chunk being gathered. Its buffers never grow.
///
/// A match has at least four bytes and starts less than [`STOP`] and a window
/// after the chunk does, so there are fewer than [`MAX_LITS`] literals and
/// [`MAX_SEQS`] sequences.
struct Chunk {
    lits: Box<[u8]>,
    n_lits: usize,
    cmds: Box<[u8]>,
    n_seqs: usize,
    lens: Box<[u8]>,
    n_lens: usize,
    offs: Box<[[u8; 2]]>,
    n_offs: usize,
    longs: Vec<u8>,
}

/// Where the search is.
struct Place {
    /// Where in the input the base is. All positions count from there.
    base: usize,
    /// The next position to look at.
    pos: isize,
    /// Where the literals since the last match start.
    from: isize,
    /// The last two offsets, negated.
    last: isize,
    second: isize,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            table: Box::new(Table([0; 1 << LOG])),
            chunk: Chunk {
                lits: vec![0; MAX_LITS + SLACK].into(),
                n_lits: 0,
                cmds: vec![0; MAX_SEQS].into(),
                n_seqs: 0,
                lens: vec![0; 2 * MAX_SEQS].into(),
                n_lens: 0,
                offs: vec![[0; 2]; MAX_SEQS].into(),
                n_offs: 0,
                // Each takes up to four bytes and stands for over 224 of the
                // chunk, or is the last match, which may go on past its end.
                longs: Vec::with_capacity(4 * (CHUNK / LONG as usize + 2)),
            },
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self
    }

    /// Appends the coded block for `src` to `dst`. Returns false, leaving
    /// `dst` as it was, if the block does not shrink.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        match (self.fast_x86, src.len() <= SHORT) {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            (true, true) => unsafe { self.encode_x86::<SHORT_LOG>(dst, src) },
            // SAFETY: as above.
            #[cfg(target_arch = "x86_64")]
            (true, false) => unsafe { self.encode_x86::<LOG>(dst, src) },
            (_, true) => self.encode_any::<Plain, SHORT_LOG>(dst, src),
            (_, false) => self.encode_any::<Plain, LOG>(dst, src),
        }
    }

    /// [`encode_any`](Self::encode_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn encode_x86<const BITS: u32>(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        self.encode_any::<x86::V3, BITS>(dst, src)
    }

    /// The coder, for a table of `1 << BITS` entries.
    #[inline(always)]
    fn encode_any<K: Kernel, const BITS: u32>(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        if src.len() < 64 {
            return false;
        }
        self.table.0[..1 << BITS].fill(FIRST as u16 - 1);
        let mut at = Place {
            base: 0,
            pos: FIRST,
            from: 0,
            last: -(FIRST_REPS[0] as isize),
            second: -(FIRST_REPS[1] as isize),
        };
        let start = dst.len();
        // The input up to here is in `dst`. Always in fewer bytes, so `dst`
        // needs no more room than the input takes.
        let mut done = 0;
        let mut chunk = 0;
        while chunk < src.len() {
            let mut end = (chunk + STOP).min(src.len());
            let (last, second) = (at.last, at.second);
            self.chunk.clear();
            self.search::<K, BITS>(src, &mut at, end.min(src.len().saturating_sub(PAST)));
            if end == src.len() {
                self.search_end::<BITS>(src, &mut at);
            }
            let from = (at.base as isize + at.from) as usize;
            // The last match may have gone past the end.
            end = end.max(from);
            let rest = &src[from..end];
            if self.chunk.n_seqs > 0
                && plain_size(chunk - done) + self.chunk.size() + rest.len() < end - done
            {
                put_plain(dst, &src[done..chunk]);
                self.chunk.write(dst, rest);
                done = end;
            } else {
                // Not worth it. The bytes become literals, which are not
                // copied until a later chunk is worth it: often none is.
                (at.last, at.second) = (last, second);
            }
            at.from = end as isize - at.base as isize;
            at.pos = at.pos.max(at.from);
            chunk = end;
        }
        let rest = &src[done..];
        if dst.len() - start + plain_size(rest.len()) >= src.len() {
            dst.truncate(start);
            return false;
        }
        put_plain(dst, rest);
        true
    }

    /// Finds matches from `at` on until input position `end`, which must be
    /// at least [`PAST`] before the end of the input, or 0.
    #[inline(always)]
    fn search<K: Kernel, const BITS: u32>(&mut self, src: &[u8], at: &mut Place, end: usize) {
        assert!(end == 0 || end + PAST <= src.len());
        let (t, c) = (&mut self.table.0, &mut self.chunk);
        let mut out = Out {
            lits: c.lits.as_mut_ptr(),
            cmds: c.cmds.as_mut_ptr(),
            lens: c.lens.as_mut_ptr(),
            offs: c.offs.as_mut_ptr(),
        };
        let Place {
            mut base,
            mut pos,
            mut from,
            mut last,
            mut second,
        } = *at;
        loop {
            if pos >= LIMIT {
                let by = (pos - (LIMIT - STEP)) / STEP * STEP;
                move_base(t, by);
                base += by as usize;
                pos -= by;
                from -= by;
            }
            let limit = LIMIT.min(end as isize - base as isize);
            if pos >= limit {
                break;
            }
            let text = Text::new(src, base);
            // SAFETY: a round starts more than PAST bytes before the end of
            // the input. It looks at up to 26 positions after that, compares
            // up to 36 bytes there, and reads up to eight more from where the
            // match ends: 70 in all. Longer matches are left to `more`, which
            // stops eight bytes early.
            //
            // Table entries and recent offsets lead to earlier positions, and
            // to ones with eight bytes in front of them. For entries this is
            // so from the start, and later the base has moved. An entry from
            // after a match may be wrong because its position did not fit 16
            // bits, but it is still an earlier position, and the base moves
            // before it is used.
            //
            // The buffers have room: see `Chunk`. All that is written past
            // the current end is up to 32 bytes of literals and a unit of
            // each other part.
            unsafe {
                'round: while pos < limit {
                    // Where does the last offset next give four bytes?
                    let equal = text.same::<K>(pos, pos + last);
                    let two = equal & equal >> 1;
                    let four = two & two >> 2;
                    let first = pos;
                    let next = pos + (four | 1 << WINDOW).trailing_zeros() as isize;
                    // The table may have something well before that.
                    let stop = next - LEAD;
                    let (cand, mut n, whole) = 'found: {
                        while pos < stop {
                            let v = text.u64(pos);
                            let e = &mut t[hash::<BITS>(v)];
                            let cand = *e as isize;
                            *e = pos as u16;
                            debug_assert!(cand < pos && pos < 1 << 16);
                            if text.u32(cand) == v as u32 {
                                let same = text.same::<K>(pos + 4, cand + 4);
                                let n = 4 + same.trailing_ones();
                                break 'found (cand, n as usize, same == u32::MAX);
                            }
                            pos += 1;
                        }
                        if four == 0 {
                            // The longer nothing is found, the more to skip.
                            pos = stop + ((stop - from) >> 4).min(1024);
                            continue 'round;
                        }
                        pos = next;
                        let k = (next - first) as u32;
                        let n = (equal >> k).trailing_ones();
                        (pos + last, n as usize, k + n == 32)
                    };
                    let d = cand - pos;
                    // The match may start before the position it was found at.
                    let run = (pos - from) as usize;
                    let x = text.u64(pos - 8) ^ text.u64(cand - 8);
                    let back = ((x.leading_zeros() >> 3) as usize).min(run);
                    let ll = run - back;
                    copy32(text.at(from, 32), out.lits);
                    out.len(ll, LL);
                    if ll > 32 {
                        unlikely();
                        let mut k = 32;
                        while k < ll {
                            copy32(text.at(from + k as isize, 32), out.lits.add(k));
                            k += 32;
                        }
                        if ll >= LL + LONG as usize {
                            *out.lens.sub(1) = long(&mut c.longs, ll - LL);
                        }
                    }
                    out.lits = out.lits.add(ll);
                    if whole {
                        unlikely();
                        n = K::more(text, pos, d, n);
                    }
                    let ml = n + back;
                    let moved = d != last;
                    let new = moved & (d != second);
                    // 0 for the last offset, 1 for the second, 3 for a new one.
                    out.cmd(ll, ml, moved as u32 | (new as u32) << 1);
                    *out.offs = (d as u16).wrapping_neg().to_le_bytes();
                    out.offs = out.offs.add(new as usize);
                    out.len(ml, ML);
                    if ml >= ML + LONG as usize {
                        *out.lens.sub(1) = long(&mut c.longs, ml - ML);
                    }
                    second = if moved { last } else { second };
                    last = d;
                    let found = pos;
                    pos += n as isize;
                    from = pos;
                    t[hash::<BITS>(text.u64(pos - 2))] = (pos - 2) as u16;
                    t[hash::<BITS>(text.u64(found + 2))] = (found + 2) as u16;
                    // Text often goes on at the offset before.
                    if text.u32(pos) == text.u32(pos + second) && pos < limit {
                        unlikely();
                        let same = text.same::<K>(pos + 4, pos + second + 4);
                        let mut n = 4 + same.trailing_ones() as usize;
                        if same == u32::MAX {
                            n = K::more(text, pos, second, n);
                        }
                        out.cmd(0, n, 1);
                        out.len(n, ML);
                        if n >= ML + LONG as usize {
                            *out.lens.sub(1) = long(&mut c.longs, n - ML);
                        }
                        t[hash::<BITS>(text.u64(pos))] = pos as u16;
                        pos += n as isize;
                        from = pos;
                        (last, second) = (second, last);
                    }
                }
            }
        }
        *at = Place {
            base,
            pos,
            from,
            last,
            second,
        };
        // SAFETY: each pointer started in the buffer it is compared with and
        // only moved on within it.
        unsafe {
            c.n_lits = out.lits.offset_from(c.lits.as_ptr()) as usize;
            c.n_seqs = out.cmds.offset_from(c.cmds.as_ptr()) as usize;
            c.n_lens = out.lens.offset_from(c.lens.as_ptr()) as usize;
            c.n_offs = out.offs.offset_from(c.offs.as_ptr()) as usize;
        }
        debug_assert!(c.n_lits <= MAX_LITS && c.n_seqs <= MAX_SEQS);
    }

    /// Finds the last matches, where [`search`](Self::search) has no room.
    /// Every step is checked.
    #[inline(never)]
    fn search_end<const BITS: u32>(&mut self, src: &[u8], at: &mut Place) {
        let text = Bytes(src);
        let mut pos = at.base + at.pos as usize;
        let mut from = (at.base as isize + at.from) as usize;
        while let Some(v) = src.get(pos..pos + 8) {
            let h = hash::<BITS>(u64::from_le_bytes(v.try_into().unwrap()));
            let e = &mut self.table.0[h];
            let cand = at.base + *e as usize;
            // This still fits: the search went on until PAST bytes before the
            // end and left off below LIMIT.
            *e = (pos - at.base) as u16;
            let offs = [-at.last as usize, -at.second as usize, pos - cand];
            let same = |&off: &usize| src[pos - off..][..4] == v[..4];
            let Some(i) = offs.iter().position(same) else {
                pos += 1;
                continue;
            };
            let off = offs[i];
            let back = text.common_before(pos, off, from);
            let n = text.common(pos - off, pos);
            let kind = [0, 1, 3][i];
            self.chunk.push(&src[from..pos - back], back + n, kind, off);
            if kind != 0 {
                at.second = at.last;
                at.last = -(off as isize);
            }
            pos += n;
            from = pos;
        }
        at.pos = (pos - at.base) as isize;
        at.from = from as isize - at.base as isize;
    }
}

/// Moves all positions in the table back by `by`, a multiple of [`STEP`].
/// Those that the base has passed become the base.
#[inline(always)]
fn move_base(table: &mut [u16; 1 << LOG], by: isize) {
    if let Ok(by) = u16::try_from(by) {
        for e in table {
            *e = e.saturating_sub(by);
        }
    } else {
        table.fill(0);
    }
}

/// Marks the branch it is called in as unlikely.
#[cold]
#[inline(never)]
fn unlikely() {}

/// Returns the length byte for `n` and adds the long length bytes it takes.
#[cold]
#[inline(never)]
fn long(longs: &mut Vec<u8>, n: usize) -> u8 {
    let (b, more, k) = split_long(n as u32);
    longs.extend_from_slice(&more[..k]);
    b
}

/// The input, read without bounds checks. Positions count from the base.
#[derive(Clone, Copy)]
struct Text<'a> {
    src: &'a [u8],
    base: *const u8,
}

impl<'a> Text<'a> {
    #[inline(always)]
    fn new(src: &'a [u8], base: usize) -> Self {
        Text {
            src,
            base: src[base..].as_ptr(),
        }
    }

    /// A pointer to position `i`.
    ///
    /// # Safety
    /// The `n` bytes from there on must be in the input.
    #[inline(always)]
    unsafe fn at(self, i: isize, n: usize) -> *const u8 {
        // SAFETY: the base is in the input and so is `i`, says the caller.
        unsafe {
            let at = self.base.offset_from(self.src.as_ptr()) + i;
            debug_assert!(at >= 0 && at as usize + n <= self.src.len());
            self.base.offset(i)
        }
    }

    /// # Safety
    /// The four bytes at `i` must be in the input.
    #[inline(always)]
    unsafe fn u32(self, i: isize) -> u32 {
        // SAFETY: the caller keeps the read in bounds.
        u32::from_le(unsafe { self.at(i, 4).cast::<u32>().read_unaligned() })
    }

    /// # Safety
    /// The eight bytes at `i` must be in the input.
    #[inline(always)]
    unsafe fn u64(self, i: isize) -> u64 {
        // SAFETY: the caller keeps the read in bounds.
        u64::from_le(unsafe { self.at(i, 8).cast::<u64>().read_unaligned() })
    }

    /// Tells which of the 32 bytes at `i` and at `j` are equal, a bit each.
    ///
    /// # Safety
    /// All of them must be in the input.
    #[inline(always)]
    unsafe fn same<K: Kernel>(self, i: isize, j: isize) -> u32 {
        // SAFETY: the caller keeps both reads in bounds.
        unsafe { K::same(self.at(i, 32), self.at(j, 32)) }
    }

    /// The length of the match at `i` with what is at `i + d`, of which `n`
    /// bytes are known. The last eight bytes of the input are left out.
    ///
    /// # Safety
    /// `i + d` must be in the input, `d` below 0, and `i + n` at least eight
    /// bytes before the end of the input.
    #[inline(always)]
    unsafe fn more<K: Kernel>(self, i: isize, d: isize, mut n: usize) -> usize {
        // SAFETY: the bytes compared are before `max`, which counts from `i`,
        // and `d` bytes earlier.
        unsafe {
            let left = self.src.as_ptr_range().end.offset_from(self.base) - i;
            let max = left as usize - 8;
            while n + 32 <= max {
                let at = i + n as isize;
                let same = self.same::<K>(at, at + d);
                if same != u32::MAX {
                    return n + same.trailing_ones() as usize;
                }
                n += 32;
            }
            while n < max && *self.at(i + n as isize, 1) == *self.at(i + n as isize + d, 1) {
                n += 1;
            }
            n
        }
    }
}

/// Where the parts of a chunk go on.
struct Out {
    lits: *mut u8,
    cmds: *mut u8,
    lens: *mut u8,
    offs: *mut [u8; 2],
}

impl Out {
    /// Adds a command.
    ///
    /// # Safety
    /// There must be room for one.
    #[inline(always)]
    unsafe fn cmd(&mut self, ll: usize, ml: usize, kind: u32) {
        // SAFETY: the caller vouches for the room.
        unsafe {
            *self.cmds = command(ll as u32, ml as u32, kind);
            self.cmds = self.cmds.add(1);
        }
    }

    /// Adds a length byte for `n - min` if `n` is at least `min`.
    ///
    /// # Safety
    /// There must be room for one.
    #[inline(always)]
    unsafe fn len(&mut self, n: usize, min: usize) {
        // SAFETY: the caller vouches for the room. The byte is written always
        // and kept only if needed: that is hard to predict.
        unsafe {
            *self.lens = n.wrapping_sub(min) as u8;
            self.lens = self.lens.add((n >= min) as usize);
        }
    }
}

impl Chunk {
    fn clear(&mut self) {
        self.n_lits = 0;
        self.n_seqs = 0;
        self.n_lens = 0;
        self.n_offs = 0;
        self.longs.clear();
    }

    /// Adds a sequence, with every step checked.
    fn push(&mut self, lits: &[u8], ml: usize, kind: u32, off: usize) {
        self.lits[self.n_lits..][..lits.len()].copy_from_slice(lits);
        self.n_lits += lits.len();
        self.cmds[self.n_seqs] = command(lits.len() as u32, ml as u32, kind);
        self.n_seqs += 1;
        if kind == 3 {
            self.offs[self.n_offs] = (off as u16).to_le_bytes();
            self.n_offs += 1;
        }
        for (n, min) in [(lits.len(), LL), (ml, ML)] {
            if n >= min {
                let x = n - min;
                self.lens[self.n_lens] = if x < LONG as usize {
                    x as u8
                } else {
                    long(&mut self.longs, x)
                };
                self.n_lens += 1;
            }
        }
    }

    /// The most bytes [`write`](Self::write) can take without the literals it
    /// is given.
    fn size(&self) -> usize {
        // The flags, five counts of up to three bytes, and three modes.
        const HEAD: usize = 19;
        HEAD + self.n_lits + self.n_seqs + self.n_lens + 2 * self.n_offs + self.longs.len()
    }

    /// Writes the chunk, which has `rest` as its last literals.
    fn write(&self, dst: &mut Vec<u8>, rest: &[u8]) {
        let small = (1..SMALL).contains(&self.n_seqs);
        let longs = small && !self.longs.is_empty();
        let more = [(small, FLAG_SMALL), (longs, FLAG_LONGS)];
        dst.push(
            more.iter()
                .fold(FLAG_NEAR, |f, &(is, bit)| f | is as u8 * bit),
        );
        varint::put(dst, (self.n_lits + rest.len()) as u64);
        varint::put(dst, self.n_seqs as u64);
        // All sections are raw.
        dst.push(huff::MODE_RAW);
        dst.extend_from_slice(&self.lits[..self.n_lits]);
        dst.extend_from_slice(rest);
        if small {
            dst.extend_from_slice(&self.cmds[..self.n_seqs]);
            dst.extend_from_slice(&self.lens[..self.n_lens]);
            dst.extend_from_slice(self.offs[..self.n_offs].as_flattened());
            if longs {
                varint::put(dst, self.longs.len() as u64);
                dst.extend_from_slice(&self.longs);
            }
            return;
        }
        varint::put(dst, self.n_offs as u64);
        varint::put(dst, self.n_lens as u64);
        varint::put(dst, self.longs.len() as u64);
        huff::raw(dst, &self.cmds[..self.n_seqs]);
        huff::raw(dst, &self.lens[..self.n_lens]);
        dst.extend_from_slice(self.offs[..self.n_offs].as_flattened());
        dst.extend_from_slice(&self.longs);
    }
}

/// Writes literals as chunks with nothing else.
fn put_plain(dst: &mut Vec<u8>, lits: &[u8]) {
    for lits in lits.chunks(MAX_LITS) {
        dst.push(FLAG_NEAR);
        varint::put(dst, lits.len() as u64);
        varint::put(dst, 0);
        huff::raw(dst, lits);
    }
}

/// The most bytes [`put_plain`] can take for `n` literals.
fn plain_size(n: usize) -> usize {
    // The flags, a count of up to three bytes, one of zero and a mode.
    n + 6 * n.div_ceil(MAX_LITS)
}

/// The parts of the encoder that have a version for newer CPUs.
trait Kernel {
    /// Tells which of the 32 bytes at `a` and at `b` are equal, a bit each.
    ///
    /// # Safety
    /// Both ranges must be valid.
    unsafe fn same(a: *const u8, b: *const u8) -> u32;

    /// [`Text::more`], out of line.
    ///
    /// # Safety
    /// As for `Text::more`.
    unsafe fn more(text: Text, i: isize, d: isize, n: usize) -> usize;
}

struct Plain;

impl Kernel for Plain {
    #[inline(always)]
    unsafe fn same(a: *const u8, b: *const u8) -> u32 {
        // SAFETY: the caller vouches for both.
        let (a, b) = unsafe {
            (
                a.cast::<[u8; 32]>().read_unaligned(),
                b.cast::<[u8; 32]>().read_unaligned(),
            )
        };
        let mut same = 0;
        for k in 0..32 {
            same |= ((a[k] == b[k]) as u32) << k;
        }
        same
    }

    #[inline(never)]
    unsafe fn more(text: Text, i: isize, d: isize, n: usize) -> usize {
        // SAFETY: as promised by the caller.
        unsafe { text.more::<Self>(i, d, n) }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    /// Kernel for x86-64-v3. Its methods are only for code compiled for that.
    pub(super) struct V3;

    impl Kernel for V3 {
        #[inline(always)]
        unsafe fn same(a: *const u8, b: *const u8) -> u32 {
            // SAFETY: only used in code compiled for x86-64-v3, and the
            // caller vouches for both ranges.
            unsafe {
                let (a, b) = (_mm256_loadu_si256(a.cast()), _mm256_loadu_si256(b.cast()));
                _mm256_movemask_epi8(_mm256_cmpeq_epi8(a, b)) as u32
            }
        }

        #[inline(always)]
        unsafe fn more(text: Text, i: isize, d: isize, n: usize) -> usize {
            // SAFETY: only used in code compiled for x86-64-v3; the rest is
            // as promised by the caller.
            unsafe { more_x86(text, i, d, n) }
        }
    }

    /// [`Text::more`] compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT, and as for `Text::more`.
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    #[inline(never)]
    unsafe fn more_x86(text: Text, i: isize, d: isize, n: usize) -> usize {
        // SAFETY: as promised by the caller.
        unsafe { text.more::<V3>(i, d, n) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lzdec::Decoder;
    use crate::testrng::Rng;

    fn noise(r: &mut Rng, n: usize) -> Vec<u8> {
        (0..n).map(|_| r.next() as u8).collect()
    }

    /// Both encoders and the decoder, kept from one input to the next.
    struct Check {
        fast: Encoder,
        plain: Encoder,
        dec: Decoder,
    }

    impl Check {
        fn new() -> Self {
            Check {
                fast: Encoder::new(),
                plain: Encoder::new().plain(),
                dec: Decoder::default(),
            }
        }

        /// Both must write the same, within the room the input takes, and it
        /// must decode to the input. Returns its size if it shrank.
        fn run(&mut self, src: &[u8]) -> Option<usize> {
            let mut enc = Vec::with_capacity(1 + src.len());
            enc.push(b'x');
            let room = enc.capacity();
            let shrank = self.fast.encode(&mut enc, src);
            assert_eq!(enc.capacity(), room);
            let mut same = Vec::new();
            assert_eq!(self.plain.encode(&mut same, src), shrank);
            assert!(enc[1..] == same);
            if !shrank {
                assert!(same.is_empty());
                return None;
            }
            assert!(same.len() < src.len());
            let mut out = vec![0; src.len()];
            self.dec.decode(&mut out, &same).expect("decode");
            assert!(out == src);
            Some(same.len())
        }
    }

    /// Every length for which the careful search does all or much of the work.
    #[test]
    fn short_inputs() {
        let mut r = Rng::new(1);
        let mut c = Check::new();
        for n in (0..5 * PAST).chain(SHORT - 2..SHORT + 3) {
            for period in [1, 2, 3, 4, 5, 8, 9, 31, 32, 33, 64, 100] {
                let word = noise(&mut r, period);
                let src: Vec<u8> = word.iter().cycle().take(n).copied().collect();
                let size = c.run(&src);
                assert!(size.is_some() || n < 64.max(period + 40), "{n} {period}");
            }
            for symbols in [2, 4, 16] {
                let src: Vec<u8> = (0..n).map(|_| r.below(symbols) as u8).collect();
                c.run(&src);
            }
        }
    }

    /// Matches in the places and of the lengths that take the fast search
    /// closest to the end of the input.
    #[test]
    fn matches_near_the_end() {
        let mut r = Rng::new(8);
        let mut c = Check::new();
        let (x, w) = (noise(&mut r, 8), noise(&mut r, 48));
        for gap in [0, 1, 2, 24, 25, 26, 27, 28, 29] {
            for n in [4, 7, 8, 28, 31, 32, 35, 36, 37, 48] {
                for after in 0..PAST + 4 {
                    let (a, b) = (noise(&mut r, gap), noise(&mut r, gap));
                    let after = noise(&mut r, after);
                    // The second `x` is a match, so the search starts anew
                    // right after it. The next is at the same offset or not.
                    for first in [[&x[..], &a, &w], [&w[..], &a, &x]] {
                        let src = [&first.concat(), &x, &b, &w[..n], &after].concat();
                        c.run(&src);
                    }
                }
            }
        }
    }

    /// Repeats at distances around all that a 16-bit position can and cannot
    /// reach, before and after the base has moved.
    #[test]
    fn far_matches() {
        let mut r = Rng::new(2);
        let mut c = Check::new();
        let word = noise(&mut r, 60);
        for start in [0, 9, 100, 16_300, 40_000, 65_300, 65_408, 100_000] {
            for back in [
                16_384, 49_000, 49_024, 49_100, 65_398, 65_408, 65_535, 65_536, 65_537, 70_000,
            ] {
                // Runs, because the search skips through noise.
                let mut src = vec![1; start];
                src.extend_from_slice(&word);
                src.resize(start + back, 0);
                src.extend_from_slice(&word);
                src.extend(noise(&mut r, 150));
                let size = c.run(&src).expect("it has a long run");
                // What the base leaves in reach at any time is found.
                if start > 0 && back <= (LIMIT - STEP) as usize {
                    assert!(size < 60 + 150 + 50, "{start} {back}");
                }
            }
        }
    }

    /// Matches that end far past what fits 16 bits, with more to find after.
    #[test]
    fn long_matches() {
        let mut r = Rng::new(3);
        let mut c = Check::new();
        let word = noise(&mut r, 50);
        for start in [0, 1, 20, 5000, 65_000] {
            for n in [
                4, 35, 36, 37, 65_390, 65_535, 65_536, 65_545, 81_920, 131_080, 262_080, 262_144,
                300_000, 1_000_000,
            ] {
                for period in [1, 3, 40, 40_000] {
                    let mut src = noise(&mut r, start);
                    let unit = noise(&mut r, period);
                    src.extend(unit.iter().cycle().take(n + period));
                    for k in [0, 1, 7, 100] {
                        src.extend_from_slice(&word);
                        src.extend(noise(&mut r, k));
                    }
                    src.extend(unit.iter().cycle().take(n));
                    let size = c.run(&src);
                    assert!(size.is_some() || n < 100 || period > 100);
                }
            }
        }
    }

    /// Dense matches of all lengths up to and over the ends of chunks, which
    /// come later when one ends in a long match.
    #[test]
    fn chunk_borders() {
        let mut r = Rng::new(4);
        let mut c = Check::new();
        for case in 0..60 {
            let mut src = noise(&mut r, 100);
            while src.len() < (1 + case % 3) * STOP + 600 {
                let n = match r.below(if case % 2 == 0 { 100_000 } else { 5000 }) {
                    0 => 1000 + r.below(300_000),
                    1..500 => 30 + r.below(400),
                    _ => 4 + r.below(30),
                };
                let from = src.len() - 1 - r.below(src.len().min(60_000) as u32) as usize;
                for i in from..from + n as usize {
                    src.push(src[i]);
                }
                let k = if r.below(3) == 0 { 0 } else { r.below(40) };
                src.extend(noise(&mut r, k as usize));
            }
            src.truncate(src.len() - r.below(500) as usize);
            c.run(&src).expect("it repeats");
        }
    }

    /// Chunks with nothing to gain are kept back as literals until one with
    /// something does come, or for good.
    #[test]
    fn noise_and_text() {
        let mut r = Rng::new(5);
        let mut c = Check::new();
        let text = b"the quick brown fox jumps over the lazy dog, ".repeat(200);
        for n in [
            0,
            1,
            1000,
            STOP - 1,
            STOP,
            STOP + 1,
            MAX_LITS,
            3 * MAX_LITS + 5,
        ] {
            let hiss = noise(&mut r, n);
            assert_eq!(c.run(&hiss), None);
            // At most six bytes for each chunk of it.
            let most = n + 6 * (n / MAX_LITS + 1) + 200;
            // The search may skip some way into the text.
            let after = [&hiss[..], &text].concat();
            assert!(c.run(&after).is_some_and(|size| size < most + 1100));
            let before = [&text[..], &hiss].concat();
            assert!(c.run(&before).is_some_and(|size| size < most));
            let between = [&text[..], &hiss, &text].concat();
            assert!(c.run(&between).is_some_and(|size| size < most + 1100));
        }
    }

    /// The decoder never sees the offsets of a chunk that was given up.
    #[test]
    fn given_up_chunks_leave_no_offsets() {
        let mut r = Rng::new(6);
        let mut c = Check::new();
        for gap in [11, 17, 40] {
            // One short match, which does not pay for a chunk.
            let mut src = noise(&mut r, STOP);
            src.copy_within(12..20, 12 + gap);
            assert_eq!(c.run(&src), None);
            // The next chunk starts at the offset it had.
            let unit = noise(&mut r, gap);
            src.extend(unit.iter().cycle().take(5000));
            let size = c.run(&src).expect("it repeats");
            assert!(size < STOP + 2000);
        }
    }

    /// What was coded before makes no difference, whichever part of the table
    /// it used.
    #[test]
    fn history_does_not_matter() {
        let mut r = Rng::new(7);
        let inputs: Vec<Vec<u8>> = (0..24)
            .map(|i| {
                let symbols = 2 + i % 5;
                let most = [200_000, SHORT as u32][i as usize % 2];
                let n = r.below(most) as usize;
                (0..n).map(|_| r.below(symbols) as u8).collect()
            })
            .collect();
        let mut warm = Encoder::new();
        for src in inputs.iter().chain(&inputs) {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            warm.encode(&mut a, src);
            Encoder::new().encode(&mut b, src);
            assert!(a == b);
        }
    }
}
