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
//!
//! A chunk is laid out for its decoder, `neardec`, and for writing literals
//! straight to where they belong:
//!
//! ```text
//! u8   flags: bit 1, and bit 2 or not
//! u32  literals
//! u24  length bytes, u24 new offsets, u24 long length bytes, u24 sequences
//!      or, with bit 2, a varint each for these five numbers
//! the literals
//! the length bytes
//! the new offsets, less 1, a u16 each
//! the long length bytes
//! the commands, one byte a sequence
//! ```
//!
//! A command packs three fields: bits 0-2 the literal count (7 means 7 plus a
//! length byte), bits 3-6 the match length less 4 (15 means 19 plus a length
//! byte), and bit 7 whether the match takes the next new offset or the last one
//! again. The first match of a chunk has a new one. Length bytes are as in the
//! chunks of other levels.

use crate::dict;
use crate::lz::{FIRST_REPS, FLAG_NEAR, FLAG_SMALL, LONG, SMALLER, copy32, split_long};
use crate::parse::Bytes;
use crate::varint;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::OnceLock;

/// The table has `1 << LOG` entries.
const LOG: u32 = 14;
/// Inputs of up to `SHORT` bytes use only `1 << SHORT_LOG` of them. Clearing
/// all would take longer than the rest.
const SHORT_LOG: u32 = 12;
const SHORT: usize = 1 << 12;
/// How many bits of the text go into a hash: seven bytes and a bit of the
/// next. With fewer there would be more matches, but short ones that save
/// little and take as long as any.
const OF: u32 = 57;
/// The same for inputs of up to [`PIECE`] bytes, which have fewer long matches.
const OF_PIECE: u32 = 40;
const PIECE: usize = 1 << 17;
/// The fast search stops this far before the end of the input, because it
/// reads past the position it is at.
const PAST: usize = 96;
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
/// Input bytes after which a chunk ends. Short chunks keep what they gather in
/// the nearest caches, and cost under 0.03%.
const STOP: usize = 1 << (16 - SMALLER);
/// The most sequences a chunk can have. A match has at least four bytes, and
/// the last starts less than a window after the chunk should end.
const MAX_SEQS: usize = (STOP + WINDOW as usize) / MIN + 1;

/// The shortest match.
const MIN: usize = 4;
/// Lengths from these on take a length byte.
pub(crate) const LL: usize = 7;
pub(crate) const ML: usize = 15 + MIN;
/// Commands from here on take a new offset.
pub(crate) const NEW: u8 = 1 << 7;
/// The most bytes in front of a chunk's literals.
pub(crate) const HEAD: usize = 17;
/// Chunks with fewer literals than this have a shorter head. They are written
/// where a long one would leave them, and moved once it is known.
const SHORT_HEAD: usize = 1 << 12;

/// The head of a chunk with so many literals, length bytes, new offsets, long
/// length bytes and sequences, and how many bytes of it count.
fn head(counts: [usize; 5]) -> ([u8; HEAD], usize) {
    let mut b = [0; HEAD];
    b[0] = FLAG_NEAR;
    if counts[0] < SHORT_HEAD {
        b[0] |= FLAG_SMALL;
        // Two bytes and then at most three each.
        let n = (counts.iter()).fold(1, |at, &n| varint::set(&mut b, at, n as u64));
        return (b, n);
    }
    b[1..5].copy_from_slice(&(counts[0] as u32).to_le_bytes());
    for (b, n) in b[5..].chunks_mut(3).zip(&counts[1..]) {
        b.copy_from_slice(&(*n as u32).to_le_bytes()[..3]);
    }
    (b, HEAD)
}

#[inline(always)]
fn command(ll: usize, ml: usize, new: bool) -> u8 {
    ll.min(LL) as u8 | ((ml - MIN).min(ML - MIN) as u8) << 3 | (new as u8) << 7
}

/// A command's literal count, its match length, both without their length
/// bytes, and whether it takes a new offset.
#[inline(always)]
pub(crate) fn fields(cmd: u8) -> (u8, u8, bool) {
    (cmd & 7, (cmd >> 3 & 15) + MIN as u8, cmd >= NEW)
}

/// Hashes the low `OF` bits of `v` for a table of `1 << BITS` entries.
#[inline(always)]
fn hash<const BITS: u32, const OF: u32>(v: u64) -> usize {
    (v.wrapping_mul(0x9E37_79B1_85EB_CA87 << (64 - OF)) >> (64 - BITS)) as usize
}

/// The last position with each hash. Aligned because moving the base goes
/// through all of it with vectors, which are slow across cache lines.
#[repr(align(64))]
struct Table([u16; 1 << LOG]);

/// Compresses blocks. Keep one per thread to reuse its buffers.
pub(crate) struct Encoder {
    table: Box<Table>,
    /// For blocks that follow each other, where the base is.
    base: usize,
    chunk: Chunk,
    fast_x86: bool,
}

/// The chunk being gathered, but for its literals. Its buffers never grow.
struct Chunk {
    n_lits: usize,
    cmds: Box<[u8]>,
    n_seqs: usize,
    lens: Box<[u8]>,
    n_lens: usize,
    /// The first is the last offset of the chunk before.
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
            base: 0,
            chunk: Chunk {
                n_lits: 0,
                cmds: vec![0; MAX_SEQS].into(),
                n_seqs: 0,
                lens: vec![0; 2 * MAX_SEQS].into(),
                n_lens: 0,
                offs: vec![[0; 2]; MAX_SEQS + 1].into(),
                n_offs: 0,
                // Each takes up to four bytes and stands for over 224 of the
                // chunk, or is the last match, which may go on past its end.
                longs: Vec::with_capacity(4 * (STOP / LONG as usize + 2)),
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
        if src.len() < 64 {
            return false;
        }
        let first = FIRST as u16 - 1;
        self.base = 0;
        if src.len() <= SHORT {
            self.table.0[..1 << SHORT_LOG].fill(first);
            self.encode_with::<SHORT_LOG, OF_PIECE>(dst, src, 0..src.len())
        } else if src.len() <= PIECE {
            self.table.0.fill(first);
            self.encode_with::<LOG, OF_PIECE>(dst, src, 0..src.len())
        } else {
            self.table.0.fill(first);
            self.encode_with::<LOG, OF>(dst, src, 0..src.len())
        }
    }

    /// Gets ready for blocks that follow each other, the first of which comes
    /// after the dictionary.
    pub(crate) fn link(&mut self) {
        static TABLE: OnceLock<Box<Table>> = OnceLock::new();
        let table = TABLE.get_or_init(|| {
            let mut e = Encoder::new();
            e.table.0.fill(FIRST as u16 - 1);
            e.add(dict::text(), FIRST as usize, dict::LEN);
            e.table
        });
        self.table.0.copy_from_slice(&table.0);
        self.base = 0;
    }

    /// The same as [`encode`](Self::encode) for a block that may refer to what is
    /// before it: the dictionary, or the blocks up to here. `text` has at least eight
    /// bytes more after it.
    pub(crate) fn encode_linked(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
    ) -> bool {
        // The last hashes of the block before took in what was after it.
        self.add(text, block.start - 7, block.start);
        self.encode_with::<LOG, OF_PIECE>(dst, text, block)
    }

    /// Adds the positions in `from..to` to the table.
    fn add(&mut self, src: &[u8], from: usize, to: usize) {
        for i in from..to {
            let Some(v) = src.get(i..i + 8) else { break };
            // The base is at most `LIMIT` before the end of the last block.
            let pos = (i - self.base) as u16;
            self.table.0[hash::<LOG, OF_PIECE>(u64::from_le_bytes(v.try_into().unwrap()))] = pos;
        }
    }

    /// What was at `by` in the text before is at its start now.
    pub(crate) fn slide(&mut self, by: usize) {
        // There are eight bytes in front of the base.
        let least = by + 8;
        if by > 0 && self.base < least {
            move_base(&mut self.table.0, (least - self.base) as isize);
            self.base = least;
        }
        self.base -= by;
    }

    fn encode_with<const BITS: u32, const OF: u32>(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
    ) -> bool {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.encode_x86::<BITS, OF>(dst, text, block) },
            _ => self.encode_any::<Plain, BITS, OF>(dst, text, block),
        }
    }

    /// [`encode_any`](Self::encode_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn encode_x86<const BITS: u32, const OF: u32>(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
    ) -> bool {
        self.encode_any::<x86::V3, BITS, OF>(dst, text, block)
    }

    /// The coder, for a table of `1 << BITS` entries and hashes
    /// of `OF` bits.
    #[inline(always)]
    fn encode_any<K: Kernel, const BITS: u32, const OF: u32>(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
    ) -> bool {
        let (src, from) = (&text[..block.end], block.start);
        let first = (from - self.base) as isize;
        let mut at = Place {
            base: self.base,
            pos: first.max(FIRST),
            from: first,
            last: -(FIRST_REPS[0] as isize),
            second: -(FIRST_REPS[1] as isize),
        };
        // The blocks that shrink are never longer than `src`, and literals are
        // written before it is known that they stay below that.
        let raw = src.len() - from;
        dst.reserve(raw);
        let start = dst.len();
        // The input up to here is in `dst`. Always in fewer bytes, so `dst`
        // needs no more room than the input takes.
        let mut done = from;
        let mut chunk = from;
        while chunk < src.len() {
            let mut end = (chunk + STOP).min(src.len());
            self.chunk.clear(at.last);
            // Where the literals go if the chunk is worth it. That is up to
            // two heads further on than they are in the input.
            let ahead = plain_size(chunk - done) + HEAD;
            debug_assert!(dst.len() - start + ahead <= chunk - from + 2 * HEAD);
            let room = (start + raw - dst.len()).saturating_sub(ahead);
            let lits = dst.as_mut_ptr().wrapping_add(dst.len() + ahead);
            let stop = end.min(src.len().saturating_sub(PAST));
            // SAFETY: `dst` has room for as many bytes as the input takes, and
            // the literals start at most two heads later in it than in the
            // input.
            unsafe { self.search::<K, BITS, OF>(src, &mut at, stop, lits) };
            if end == src.len() {
                let lits = dst.spare_capacity_mut().get_mut(ahead..ahead + room);
                self.search_end::<BITS, OF>(text, src.len(), &mut at, lits.unwrap_or(&mut []));
            }
            let last = (at.base as isize + at.from) as usize;
            // The last match may have gone past the end.
            end = end.max(last);
            let rest = &src[last..end];
            if self.chunk.n_seqs > 0
                && plain_size(chunk - done) + self.chunk.size(rest.len()) < end - done
            {
                let at = dst.len() + ahead;
                put_plain(dst, &src[done..chunk]);
                self.chunk.write(dst, at, rest);
                done = end;
            }
            // Otherwise it is not worth it. The bytes become literals, which
            // are not copied until a later chunk is worth it: often none is.
            at.from = end as isize - at.base as isize;
            at.pos = at.pos.max(at.from);
            chunk = end;
        }
        self.base = at.base;
        let rest = &src[done..];
        if dst.len() - start + plain_size(rest.len()) >= raw {
            dst.truncate(start);
            return false;
        }
        put_plain(dst, rest);
        true
    }

    /// Finds matches from `at` on until input position `end`, which must be
    /// at least [`PAST`] before the end of the input, or 0. The literals go to
    /// `lits`.
    ///
    /// # Safety
    /// From `lits` on there must be as much room as from `at.from` to the end
    /// of the input, less two [`HEAD`]s.
    #[inline(always)]
    unsafe fn search<K: Kernel, const BITS: u32, const OF: u32>(
        &mut self,
        src: &[u8],
        at: &mut Place,
        end: usize,
        lits: *mut u8,
    ) {
        assert!(end == 0 || end + PAST <= src.len());
        let (t, c) = (&mut self.table.0, &mut self.chunk);
        let mut out = Out {
            lits,
            cmds: c.cmds.as_mut_ptr(),
            lens: c.lens.as_mut_ptr(),
            offs: c.offs[1..].as_mut_ptr(),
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
            // The buffers have room: see `MAX_SEQS`. All that is written past
            // the current end is a unit of each. A match starts at least
            // PAST - WINDOW bytes before the end of the input, so the room
            // for literals, which ends up to two heads earlier, has 32 bytes
            // more where the last copy of them starts or ends.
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
                            let e = &mut t[hash::<BITS, OF>(v)];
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
                    out.cmd(ll, ml, d, moved);
                    out.len(ml, ML);
                    if ml >= ML + LONG as usize {
                        *out.lens.sub(1) = long(&mut c.longs, ml - ML);
                    }
                    second = if moved { last } else { second };
                    last = d;
                    let found = pos;
                    pos += n as isize;
                    from = pos;
                    t[hash::<BITS, OF>(text.u64(pos - 2))] = (pos - 2) as u16;
                    t[hash::<BITS, OF>(text.u64(found + 2))] = (found + 2) as u16;
                    // Text often goes on at the offset before.
                    if text.u32(pos) == text.u32(pos + second) && pos < limit {
                        unlikely();
                        let same = text.same::<K>(pos + 4, pos + second + 4);
                        let mut n = 4 + same.trailing_ones() as usize;
                        if same == u32::MAX {
                            n = K::more(text, pos, second, n);
                        }
                        out.cmd(0, n, second, true);
                        out.len(n, ML);
                        if n >= ML + LONG as usize {
                            *out.lens.sub(1) = long(&mut c.longs, n - ML);
                        }
                        t[hash::<BITS, OF>(text.u64(pos))] = pos as u16;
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
            c.n_lits = out.lits.offset_from(lits) as usize;
            c.n_seqs = out.cmds.offset_from(c.cmds.as_ptr()) as usize;
            c.n_lens = out.lens.offset_from(c.lens.as_ptr()) as usize;
            c.n_offs = out.offs.offset_from(c.offs.as_ptr()) as usize - 1;
        }
        debug_assert!(c.n_seqs <= MAX_SEQS);
    }

    /// Finds the last matches, where [`search`](Self::search) has no room.
    /// Every step is checked. The block ends at `end`, and if `src` goes on after that,
    /// a match may start up to [`MIN`] bytes before it. `lits` is where the chunk's literals go. If it
    /// gets full the chunk is not worth it.
    #[inline(never)]
    fn search_end<const BITS: u32, const OF: u32>(
        &mut self,
        src: &[u8],
        end: usize,
        at: &mut Place,
        lits: &mut [MaybeUninit<u8>],
    ) {
        let text = Bytes(src);
        let mut pos = at.base + at.pos as usize;
        let mut from = (at.base as isize + at.from) as usize;
        while let Some(v) = src.get(pos..pos + 8).filter(|_| pos + MIN <= end) {
            let h = hash::<BITS, OF>(u64::from_le_bytes(v.try_into().unwrap()));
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
            let n = text.common(pos - off, pos).min(end - pos);
            let some = &src[from..pos - back];
            let Some(to) = lits.get_mut(self.chunk.n_lits..self.chunk.n_lits + some.len()) else {
                break;
            };
            for (to, &b) in to.iter_mut().zip(some) {
                to.write(b);
            }
            self.chunk.push(some.len(), back + n, i != 0, off);
            if i != 0 {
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

/// Moves all positions in the table back by `by`.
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
    /// Adds a command and, if it is `new`, its negated offset `d`.
    ///
    /// # Safety
    /// There must be room for both.
    #[inline(always)]
    unsafe fn cmd(&mut self, ll: usize, ml: usize, d: isize, new: bool) {
        // SAFETY: the caller vouches for the room.
        unsafe {
            *self.cmds = command(ll, ml, new);
            self.cmds = self.cmds.add(1);
            *self.offs = less_one(d);
            self.offs = self.offs.add(new as usize);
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

/// How the negated offset `d` is written.
#[inline(always)]
fn less_one(d: isize) -> [u8; 2] {
    (!d as u16).to_le_bytes()
}

impl Chunk {
    /// Starts a chunk. `last` is the last offset before it, negated.
    fn clear(&mut self, last: isize) {
        self.n_lits = 0;
        self.n_seqs = 0;
        self.n_lens = 0;
        self.n_offs = 0;
        self.offs[0] = less_one(last);
        self.longs.clear();
    }

    /// Adds a sequence but for its literals, with every step checked.
    fn push(&mut self, ll: usize, ml: usize, new: bool, off: usize) {
        self.n_lits += ll;
        self.cmds[self.n_seqs] = command(ll, ml, new);
        self.n_seqs += 1;
        if new {
            self.n_offs += 1;
            self.offs[self.n_offs] = less_one(-(off as isize));
        }
        for (n, min) in [(ll, LL), (ml, ML)] {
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

    /// The bytes that [`write`](Self::write) takes with so many literals at the
    /// end.
    fn size(&self, rest: usize) -> usize {
        let (_, parts) = self.parts();
        let counts = self.counts(rest);
        head(counts).1 + counts[0] + parts.iter().map(|p| p.len()).sum::<usize>()
    }

    /// The new offsets, and all that follows a chunk's literals. The first match
    /// may have the last offset of the chunk before. The decoder does not know
    /// it.
    fn parts(&self) -> (usize, [&[u8]; 4]) {
        let known = (self.cmds[0] >= NEW) as usize;
        let offs = &self.offs[known..=self.n_offs];
        let parts = [
            &self.lens[..self.n_lens],
            offs.as_flattened(),
            &self.longs,
            &self.cmds[..self.n_seqs],
        ];
        (offs.len(), parts)
    }

    fn counts(&self, rest: usize) -> [usize; 5] {
        let n_offs = self.parts().0;
        let lits = self.n_lits + rest;
        [lits, self.n_lens, n_offs, self.longs.len(), self.n_seqs]
    }

    /// Writes the chunk, which has `rest` as its last literals. All the others
    /// are in the spare capacity of `dst`, at index `at`.
    fn write(&mut self, dst: &mut Vec<u8>, at: usize, rest: &[u8]) {
        let (head, n) = head(self.counts(rest.len()));
        dst.extend_from_slice(&head[..n]);
        let to = dst.len();
        assert!(self.n_lits == 0 || to <= at && at + self.n_lits <= dst.capacity());
        // SAFETY: the search wrote these bytes, in the room there is. They move
        // to where others end, which is not after them.
        unsafe {
            if to < at && self.n_lits > 0 {
                let p = dst.as_mut_ptr();
                p.add(at).copy_to(p.add(to), self.n_lits);
            }
            dst.set_len(to + self.n_lits);
        }
        dst.extend_from_slice(rest);
        let (known, [lens, offs, longs, cmds]) = self.parts();
        debug_assert!(known * 2 == offs.len());
        for part in [lens, offs, longs] {
            dst.extend_from_slice(part);
        }
        dst.push(cmds[0] | NEW);
        dst.extend_from_slice(&cmds[1..]);
    }
}

/// Writes literals as a chunk with nothing else, if there are any.
fn put_plain(dst: &mut Vec<u8>, lits: &[u8]) {
    if !lits.is_empty() {
        let (head, n) = head([lits.len(), 0, 0, 0, 0]);
        dst.extend_from_slice(&head[..n]);
        dst.extend_from_slice(lits);
    }
}

/// The bytes [`put_plain`] takes for `n` literals.
fn plain_size(n: usize) -> usize {
    if n > 0 {
        head([n, 0, 0, 0, 0]).1 + n
    } else {
        0
    }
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
            self.dec.decode(&mut out, 0, &same).expect("decode");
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
                    assert!(size < 60 + 150 + 100, "{start} {back}");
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
        for n in [0, 1, 1000, STOP - 1, STOP, STOP + 1, 1 << 18, 800_000] {
            let hiss = noise(&mut r, n);
            assert_eq!(c.run(&hiss), None);
            // At most two heads.
            let most = n + 2 * HEAD + 200;
            // The search may skip some way into the text.
            let after = [&hiss[..], &text].concat();
            let size = c.run(&after).expect("it repeats");
            // Twice, as it then looks at too few positions in a row to see them repeat.
            assert!(size < most + 2100, "{n} {size}");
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

    /// Chunks with few or no literals, and few bytes of input after those. A
    /// copy of no literals must not read what is not there either. Debug builds
    /// check that.
    #[test]
    fn little_input_after_the_literals() {
        let chunk = |lits: &[u8], lens: &[u8], offs: &[u16], longs: &[u8], cmds: &[u8]| {
            let mut c = vec![FLAG_NEAR];
            c.extend((lits.len() as u32).to_le_bytes());
            for n in [lens.len(), offs.len(), longs.len(), cmds.len()] {
                c.extend(&(n as u32).to_le_bytes()[..3]);
            }
            c.extend(lits);
            c.extend(lens);
            offs.iter().for_each(|o| c.extend(o.to_le_bytes()));
            c.extend(longs);
            c.extend(cmds);
            c
        };
        let mut decoders = [Decoder::default(), Decoder::default().plain()];
        for before in [1, 1 << 16] {
            for n in 0..40u8 {
                for ll in 0..3.min(n as usize + 1) {
                    let lits: Vec<u8> = (100..100 + n).collect();
                    let mut src = chunk(&vec![9; before], &[], &[], &[], &[]);
                    src.extend(chunk(&lits, &[], &[0], &[], &[command(ll, 8, true)]));
                    let alone = src.len();
                    src.extend(chunk(&[], &[200], &[0], &[], &[command(0, ML, true)]));

                    let (used, rest) = lits.split_at(ll);
                    let mut want = [&vec![9; before], used].concat();
                    want.resize(want.len() + 8, *want.last().unwrap());
                    want.extend_from_slice(rest);
                    want.resize(want.len() + ML + 200, *want.last().unwrap());
                    for d in &mut decoders {
                        let mut out = vec![0; want.len()];
                        d.decode(&mut out, 0, &src).expect("valid");
                        assert!(out == want, "{before} {n} {ll}");
                        // The same with the end of the input even nearer.
                        d.decode(&mut out, 0, &src[..alone]).expect_err("too short");
                    }
                }
            }
        }
    }
}
