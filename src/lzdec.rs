//! Decoder for the LZ engine; see `lz` for the format.

use crate::Error;
use crate::cpu::{WRITE_AHEAD, will_write};
use crate::fixed::{self, FIXED};
use crate::huff;
use crate::learnt;
use crate::lz::*;
use crate::neardec;
use crate::varint;
use std::ops::Range;

/// Bytes past the end of a buffer that short copies may read or write.
pub(crate) const SLACK: usize = 32;
/// Bytes that must be left of the output after a copy that is not checked.
pub(crate) const OUT_SLACK: usize = 64;

/// Bytes that the loads of length bytes may read past the last of them.
const PAST: usize = 8;

/// Expands blocks. Keep one per thread to reuse its tables.
pub(crate) struct Decoder {
    /// For literals, commands, lengths, offset symbols and the lengths of literals
    /// where those are on their own.
    codes: [huff::Decoder; 5],
    wide: huff::Wide,
    /// Sections are unpacked here, or else in what is left of the output.
    kept: [u8; KEPT + 4 * SLACK],
    /// The offsets for the next sequences. They are kept because clearing them
    /// takes longer than a small chunk.
    list: [u32; LIST],
    fast_x86: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        let [a, b, c, d] = FIXED.each_ref().map(huff::Decoder::with_fixed);
        Decoder {
            codes: [a, b, c, d, huff::Decoder::default()],
            wide: huff::Wide::default(),
            kept: [0; KEPT + 4 * SLACK],
            list: [0; LIST],
            fast_x86: crate::cpu::fast_x86(),
        }
    }
}

/// Room for the sections of a chunk.
struct Room<'a> {
    kept: &'a mut [u8],
    wide: &'a mut huff::Wide,
    /// The output, which they take from its end, and where the chunk begins.
    out: &'a mut [u8],
    from: usize,
}

impl<'a> Room<'a> {
    /// Takes `n` bytes, from the memory that is kept if it has as many left.
    fn take(&mut self, n: usize) -> Result<&'a mut [u8], Error> {
        if n <= self.kept.len() {
            return Ok(self.kept.split_off_mut(..n).unwrap());
        }
        if n > self.out.len() - self.from {
            return Err(Error::Corrupt);
        }
        Ok(self.out.split_off_mut(self.out.len() - n..).unwrap())
    }

    /// Reads the mode of a section at `src[*p]`, or takes it from the front of
    /// `modes` if there are some, and then its `n` symbols with `code`. The
    /// slice has up to `more` bytes after them.
    fn section(
        &mut self,
        code: &mut huff::Decoder,
        n: usize,
        more: usize,
        modes: &mut Option<u8>,
        src: &'a [u8],
        p: &mut usize,
    ) -> Result<&'a [u8], Error> {
        let mode = match modes {
            Some(m) => {
                let mode = *m & 3;
                *m >>= 2;
                if mode == 3 { huff::MODE_FIXED } else { mode }
            }
            None => {
                *p += 1;
                *src.get(*p - 1).ok_or(Error::Corrupt)?
            }
        };
        if mode == huff::MODE_RAW {
            let from = *p;
            *p = from + n;
            if *p > src.len() {
                return Err(Error::Corrupt);
            }
            return Ok(&src[from..src.len().min(*p + more)]);
        }
        let buf = self.take(n + more)?;
        code.decode_body(mode, &mut buf[..n], src, p, self.wide)?;
        Ok(buf)
    }
}

/// Everything one chunk's sequences are made from.
#[derive(Clone, Copy)]
pub(crate) struct Chunk<'a> {
    pub(crate) cmds: &'a [u8],
    /// Length bytes, and a few more so that several can be read at once.
    pub(crate) lens: &'a [u8],
    pub(crate) n_lens: usize,
    /// If the length bytes of literals are not among `lens`, those, in the same
    /// way.
    pub(crate) runs: &'a [u8],
    pub(crate) n_runs: usize,
    /// New offsets, all of them or what the next batch can use, with at least
    /// one more readable.
    pub(crate) offs: &'a [u32],
    pub(crate) n_offs: usize,
    pub(crate) longs: &'a [u8],
    /// Literals, with up to [`SLACK`] more bytes readable for short copies.
    pub(crate) lits: &'a [u8],
    pub(crate) n_lits: usize,
}

impl Chunk<'_> {
    /// Where the literals end, with [`SLACK`] more or as many as there are. A
    /// short copy must leave SLACK bytes before this. (Taking SLACK from the
    /// number of literals instead would let empty copies pass if there are
    /// fewer.)
    #[inline(always)]
    fn lits_end(&self) -> usize {
        self.lits.len().min(self.n_lits + SLACK)
    }
}

/// Sequences unpacked at a time.
pub(crate) const BATCH: usize = 256;
/// The length of `Offsets::list`.
const LIST: usize = 3 + SMALL + 8;
/// Stands for a length that is in `Batch::big` instead.
pub(crate) const BIG: u8 = 255;

/// Unpacked sequences. Unpacking has no hard branches and copying has nothing
/// but branches, so splitting them keeps the processor busy in both.
pub(crate) struct Batch {
    /// Literal count and match length.
    pub(crate) len: [[u8; 2]; BATCH],
    pub(crate) off: [u32; BATCH],
    /// Lengths that do not fit a byte, in order.
    pub(crate) big: [u32; 2 * BATCH],
}

/// Totals and extremes of a batch.
pub(crate) struct Sums {
    /// How many lengths are [`BIG`]. They count as that in the totals.
    pub(crate) big: usize,
    pub(crate) lits: usize,
    /// Literals and matches.
    pub(crate) total: usize,
    /// How many matches are longer than 32 bytes.
    pub(crate) wide: usize,
    pub(crate) nearest: u32,
    pub(crate) farthest: u32,
}

impl Batch {
    #[inline(always)]
    pub(crate) fn new() -> Self {
        Batch {
            len: [[0; 2]; BATCH],
            off: [0; BATCH],
            big: [0; 2 * BATCH],
        }
    }

    /// Sums up the first `n` sequences.
    #[inline(always)]
    pub(crate) fn sums(&self, n: usize) -> Sums {
        let (mut lits, mut matches, mut big, mut wide) = (0u32, 0u32, 0u32, 0u32);
        for &[l, m] in &self.len[..n] {
            wide += (m > 32) as u32;
            lits += l as u32;
            matches += m as u32;
            big += (l == BIG) as u32 + (m == BIG) as u32;
        }
        let (mut nearest, mut farthest) = (u32::MAX, 0);
        for &o in &self.off[..n] {
            nearest = nearest.min(o);
            farthest = farthest.max(o);
        }
        Sums {
            big: big as usize,
            lits: lits as usize,
            total: (lits + matches) as usize,
            wide: wide as usize,
            nearest,
            farthest,
        }
    }

    /// At least what the long lengths add up to, or so much that no buffer has
    /// room for it. Adding that to sizes of buffers does not overflow, even
    /// where `usize` has 32 bits.
    #[inline(always)]
    pub(crate) fn long(&self, sums: &Sums) -> usize {
        let most = self.big[..sums.big].iter().max().map_or(0, |&v| v as u64);
        (most * sums.big as u64).min(1 << 28) as usize
    }
}

/// Where unpacking a chunk has got to.
pub(crate) struct Cursor<'a> {
    pub(crate) lens_at: usize,
    pub(crate) runs_at: usize,
    pub(crate) offs_at: usize,
    pub(crate) longs: &'a [u8],
    pub(crate) reps: [u32; 3],
}

/// Where decoding a block has got to.
struct State<'a> {
    /// The output, or what of it a chunk may write to.
    out: &'a mut [u8],
    op: usize,
    /// Where the block ends. The output may go on, and then anything may be written
    /// there.
    end: usize,
    reps: [u32; 3],
}

/// The new offsets of a chunk, read for a batch or two at a time.
struct Offsets<'a> {
    syms: &'a [u8],
    /// The extra bits, of which there are `n_bits` bytes, and where in them
    /// the next offset is.
    bits: &'a [u8],
    n_bits: usize,
    at: usize,
    /// The last three that were used and then those to use next. The fast code
    /// reads a few past the last one.
    list: &'a mut [u32; LIST],
    have: usize,
    fast_x86: bool,
    /// For [`FLAG_HIGH`].
    high: bool,
}

impl Offsets<'_> {
    /// Makes sure that the offsets that a batch can use are there. `at` is
    /// where the next one is in the list. Returns where it has gone to.
    #[inline(always)]
    fn fill(&mut self, at: usize) -> Result<usize, Error> {
        if at > self.have {
            return Err(Error::Corrupt);
        }
        let all = self.syms.is_empty();
        if at + BATCH <= if all { self.list.len() } else { self.have } {
            return Ok(at);
        }
        self.list.copy_within(at - 3..self.have, 0);
        self.have -= at - 3;
        let room = &mut self.list[self.have..3 + 2 * BATCH];
        let n = room.len().min(self.syms.len());
        let syms = self.syms.split_off(..n).unwrap();
        let to = &mut room[..n];
        offsets(self.fast_x86, self.high, to, syms, self.bits, &mut self.at);
        self.have += n;
        if self.syms.is_empty() && self.at.div_ceil(8) != self.n_bits {
            return Err(Error::Corrupt);
        }
        Ok(3)
    }
}

impl Decoder {
    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self.codes = self.codes.map(huff::Decoder::plain);
        self
    }

    /// Decodes the block `src` into `out[from..]`, which must be exactly the
    /// block's raw length. It may refer to what is before that.
    pub(crate) fn decode(&mut self, out: &mut [u8], from: usize, src: &[u8]) -> Result<(), Error> {
        let end = out.len();
        self.decode_with(None, out, from..end, src)
    }

    /// The same for a block that follows others, with what those have taught and
    /// this one adds to. What `out` has after it may change, and helps if it is at least
    /// [`OUT_SLACK`] bytes.
    pub(crate) fn decode_linked(
        &mut self,
        learnt: &mut learnt::Decoder,
        out: &mut [u8],
        block: Range<usize>,
        src: &[u8],
    ) -> Result<(), Error> {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.decode_linked_x86(learnt, out, block, src) },
            _ => self.decode_linked_any(learnt, out, block, src),
        }
    }

    /// [`decode_linked_any`](Self::decode_linked_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1 and BMI2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2")]
    unsafe fn decode_linked_x86(
        &mut self,
        learnt: &mut learnt::Decoder,
        out: &mut [u8],
        block: Range<usize>,
        src: &[u8],
    ) -> Result<(), Error> {
        self.decode_linked_any(learnt, out, block, src)
    }

    #[inline(always)]
    fn decode_linked_any(
        &mut self,
        learnt: &mut learnt::Decoder,
        out: &mut [u8],
        block: Range<usize>,
        src: &[u8],
    ) -> Result<(), Error> {
        self.decode_with(Some(learnt), out, block, src)?;
        learnt.commit();
        Ok(())
    }

    #[inline(always)]
    fn decode_with(
        &mut self,
        mut learnt: Option<&mut learnt::Decoder>,
        out: &mut [u8],
        Range { start: from, end }: Range<usize>,
        src: &[u8],
    ) -> Result<(), Error> {
        for c in &mut self.codes {
            c.reset();
        }
        for (c, fixed) in self.codes.iter_mut().zip(fixed::codes(from)) {
            c.use_fixed(fixed);
        }
        let mut st = State {
            out,
            op: from,
            end,
            reps: FIRST_REPS,
        };
        let mut p = 0;
        while p < src.len() {
            if src[p] & FLAG_NEAR != 0 {
                if src[p] & !(FLAG_NEAR | FLAG_SMALL) != 0 {
                    return Err(Error::Corrupt);
                }
                (st.op, p) = neardec::chunk(self.fast_x86, st.out, st.op, src, p)?;
            } else if let Some(l) = &mut learnt
                && src[p] & FLAG_SMALL != 0
            {
                p = self.linked_chunk(&mut st, l, src, p)?;
            } else {
                p = self.chunk(&mut st, src, p)?;
            }
        }
        if st.op != end {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Decodes the chunk at `src[p..]` and returns where it ends.
    fn chunk(&mut self, st: &mut State, src: &[u8], mut p: usize) -> Result<usize, Error> {
        let flags = src[p];
        p += 1;
        let small = flags & FLAG_SMALL != 0;
        // Each of these goes with one kind of chunk.
        let other = if small { FLAG_SPLIT } else { FLAG_LONGS };
        if flags >= 64 || flags & other != 0 {
            return Err(Error::Corrupt);
        }
        let number = |p: &mut usize, max: usize| -> Result<usize, Error> {
            let (v, k) = varint::get(src.get(*p..).ok_or(Error::Corrupt)?).ok_or(Error::Corrupt)?;
            *p += k;
            if v > max as u64 {
                return Err(Error::Corrupt);
            }
            Ok(v as usize)
        };
        let n_lits = number(&mut p, MAX_LITS)?;
        let n_seqs = number(&mut p, MAX_SEQS)?;
        if n_lits + n_seqs == 0 || small && !(1..SMALL).contains(&n_seqs) {
            return Err(Error::Corrupt);
        }
        let [lit_code, cmd_code, len_code, off_code, run_code] = &mut self.codes;
        let delta = flags & FLAG_DELTA != 0;
        if n_seqs == 0 {
            // They go where they belong.
            let out = (st.out.get_mut(st.op..st.op + n_lits)).ok_or(Error::Corrupt)?;
            lit_code.decode(out, n_lits, src, &mut p, &mut self.wide)?;
            if delta {
                undo_delta(st.out, st.op, st.op + n_lits, st.reps[0] as usize);
            }
            st.op += n_lits;
            return Ok(p);
        }
        let mut room = Room {
            kept: &mut self.kept,
            wide: &mut self.wide,
            out: &mut *st.out,
            from: st.op,
        };
        let mut modes = None;
        if small {
            modes = Some(*src.get(p).ok_or(Error::Corrupt)?);
            p += 1;
        }
        let m = &mut modes;
        let lits = room.section(lit_code, n_lits, SLACK, m, src, &mut p)?;
        let (cmds, n_offs, mut n_lens);
        let (mut n_longs, mut n_runs) = (0, 0);
        let split = flags & FLAG_SPLIT != 0;
        if small {
            cmds = room.section(cmd_code, n_seqs, 0, m, src, &mut p)?;
            (n_offs, n_lens) = count(&cmds[..n_seqs]);
        } else {
            n_offs = number(&mut p, n_seqs)?;
            n_lens = number(&mut p, 2 * n_seqs)?;
            n_longs = number(&mut p, 8 * n_seqs)?;
            if split {
                n_runs = number(&mut p, n_seqs.min(n_lens))?;
                n_lens -= n_runs;
            }
            cmds = room.section(cmd_code, n_seqs, 0, m, src, &mut p)?;
        }
        let mut runs = &[][..];
        if split {
            runs = room.section(run_code, n_runs, PAST, m, src, &mut p)?;
        }
        let lens = room.section(len_code, n_lens, PAST, m, src, &mut p)?;
        let mut offs = Offsets {
            syms: &[],
            bits: &[],
            n_bits: 0,
            at: 0,
            list: &mut self.list,
            have: 3,
            fast_x86: self.fast_x86,
            high: flags & FLAG_HIGH != 0,
        };
        let syms = room.section(off_code, n_offs, 0, m, src, &mut p)?;
        offs.syms = &syms[..n_offs];
        let n = if small {
            let bits = offs.syms.iter().map(|&s| s as usize >> 3).sum::<usize>();
            bits.div_ceil(8)
        } else {
            number(&mut p, 4 * n_offs)?
        };
        if n > src.len() - p || n_offs == 0 && n > 0 {
            return Err(Error::Corrupt);
        }
        offs.bits = &src[p..];
        offs.n_bits = n;
        p += n;
        if flags & FLAG_LONGS != 0 {
            n_longs = number(&mut p, 8 * n_seqs)?;
        }
        let longs = src.get(p..p + n_longs).ok_or(Error::Corrupt)?;
        p += n_longs;

        let c = Chunk {
            cmds: &cmds[..n_seqs],
            lens,
            n_lens,
            runs,
            n_runs,
            offs: &[],
            n_offs,
            longs,
            lits,
            n_lits,
        };
        make_chunk(
            (&mut st.op, &mut st.reps),
            self.fast_x86,
            room.out,
            &c,
            &mut offs,
            delta,
            split,
        )?;
        Ok(p)
    }

    /// The same for a chunk with [`FLAG_SMALL`] of a block that follows others; see
    /// `linked`.
    #[inline(always)]
    fn linked_chunk(
        &mut self,
        st: &mut State,
        learnt: &mut learnt::Decoder,
        src: &[u8],
        mut p: usize,
    ) -> Result<usize, Error> {
        let head = src[p];
        p += 1;
        let (more, delta) = (head & FLAG_MORE != 0, head & FLAG_DELTA != 0);
        let mode = head >> MODE_AT;
        let mut src = src;
        if more {
            let len = src.get(p..p + 3).ok_or(Error::Corrupt)?;
            p += 3;
            let len = u32::from_le_bytes([len[0], len[1], len[2], 0]) as usize;
            src = src.get(..p + len).ok_or(Error::Corrupt)?;
        }
        let number = |p: &mut usize, max: usize| -> Result<usize, Error> {
            let (v, k) = varint::get(src.get(*p..).ok_or(Error::Corrupt)?).ok_or(Error::Corrupt)?;
            *p += k;
            if v > max as u64 {
                return Err(Error::Corrupt);
            }
            Ok(v as usize)
        };
        let n_seqs = number(&mut p, SMALL - 1)?;
        let mut room = Room {
            kept: &mut self.kept,
            wide: &mut self.wide,
            out: &mut *st.out,
            from: st.op,
        };
        let cmds = room.take(n_seqs)?;
        // If there is only one stream, the other is never read.
        let two = n_seqs >= TWO_FROM;
        let mut end = src.len();
        if two {
            let len = src.get(p..p + 2).ok_or(Error::Corrupt)?;
            p += 2;
            end = p + u16::from_le_bytes([len[0], len[1]]) as usize;
        }
        let mut bits = Streams {
            bits: [HighBits { src, at: 8 * p }, HighBits { src, at: 8 * end }],
            two,
            fast_x86: self.fast_x86,
        };
        bits.symbols(learnt.table(learnt::COMMANDS), cmds);
        let (n_offs, n_runs, n_lens, copied) = totals(cmds);
        let runs = room.take(n_runs + PAST)?;
        bits.symbols(learnt.table(learnt::RUNS), &mut runs[..n_runs]);
        let lens = room.take(n_lens + PAST)?;
        bits.symbols(learnt.table(learnt::LENGTHS), &mut lens[..n_lens]);
        let syms = room.take(n_offs)?;
        // There are fewer than SMALL.
        let list = &mut self.list[3..3 + n_offs];
        bits.offsets(learnt.table(learnt::OFFSETS), syms, list);
        let [a, b] = bits.bits.map(|b| b.at.div_ceil(8));
        p = if two { b } else { a };
        let largest = syms.iter().fold(0, |a, &b| b.max(a)) as usize;
        if a > end || two && a != end || p > src.len() || largest > MAX_OFF_SYM {
            return Err(Error::Corrupt);
        }
        let mut longs = &[][..];
        if head & FLAG_LONGS != 0 {
            let n = number(&mut p, 8 * n_seqs)?;
            longs = src.get(p..p + n).ok_or(Error::Corrupt)?;
            p += n;
        }
        let n_lits = if head & (FLAG_LONGS | FLAG_MORE) != 0 {
            number(&mut p, MAX_LITS)?
        } else {
            // All that the matches leave of the block.
            let copied = copied + lens[..n_lens].iter().map(|&l| l as usize).sum::<usize>();
            (st.end.saturating_sub(st.op))
                .checked_sub(copied)
                .ok_or(Error::Corrupt)?
        };
        if n_lits + n_seqs == 0 {
            return Err(Error::Corrupt);
        }
        if n_seqs == 0 {
            // They go where they belong.
            let out = (room.out.get_mut(st.op..st.op + n_lits)).ok_or(Error::Corrupt)?;
            if mode == huff::MODE_RAW {
                let raw = src.get(p..).filter(|s| s.len() == n_lits);
                out.copy_from_slice(raw.ok_or(Error::Corrupt)?);
            } else {
                let code = &mut self.codes[0];
                code.decode_open(mode, out, src, p, learnt.literals(), room.wide)?;
            }
            if delta {
                undo_delta(room.out, st.op, st.op + n_lits, st.reps[0] as usize);
            } else if mode != huff::MODE_RLE {
                learnt.add_literals(out);
            }
            st.op += n_lits;
            return Ok(src.len());
        }
        learnt.add(learnt::COMMANDS, cmds);
        learnt.add(learnt::RUNS, &runs[..n_runs]);
        learnt.add(learnt::LENGTHS, &lens[..n_lens]);
        learnt.add(learnt::OFFSETS, syms);
        let lits = if mode == huff::MODE_RAW {
            if src.len() - p != n_lits {
                return Err(Error::Corrupt);
            }
            &src[p..]
        } else {
            let buf = room.take(n_lits + SLACK)?;
            let out = &mut buf[..n_lits];
            let code = &mut self.codes[0];
            code.decode_open(mode, out, src, p, learnt.literals(), room.wide)?;
            buf
        };
        if !delta && mode != huff::MODE_RLE {
            learnt.add_literals(&lits[..n_lits]);
        }
        let c = Chunk {
            cmds,
            lens,
            n_lens,
            runs,
            n_runs,
            offs: &[],
            n_offs,
            longs,
            lits,
            n_lits,
        };
        let mut offs = Offsets {
            syms: &[],
            bits: &[],
            n_bits: 0,
            at: 0,
            list: &mut self.list,
            have: 3 + n_offs,
            fast_x86: self.fast_x86,
            high: false,
        };
        make_chunk(
            (&mut st.op, &mut st.reps),
            self.fast_x86,
            room.out,
            &c,
            &mut offs,
            delta,
            true,
        )?;
        Ok(src.len())
    }
}

/// How many new offsets, length bytes of literals and length bytes of matches some
/// commands take, and how long the matches are without those.
#[inline(always)]
fn totals(cmds: &[u8]) -> (usize, usize, usize, usize) {
    let (mut offs, mut runs, mut lens, mut copied) = (0u32, 0u32, 0u32, 0u32);
    for &c in cmds {
        offs += (c >= 3 << 6) as u32;
        runs += (c & 3 == 3) as u32;
        lens += (c & 60 == 60) as u32;
        copied += (c >> 2 & 15) as u32 + MIN_MATCH as u32;
    }
    let all = [offs, runs, lens, copied].map(|n| n as usize);
    (all[0], all[1], all[2], all[3])
}

/// A bit stream being read, first bits highest. Behind the end it is all zeros.
#[derive(Clone, Copy)]
struct HighBits<'a> {
    src: &'a [u8],
    /// The next bit.
    at: usize,
}

impl HighBits<'_> {
    /// The next 57 bits or more, at the top.
    #[inline(always)]
    fn load(&self) -> u64 {
        #[cold]
        fn last(src: &[u8], p: usize) -> u64 {
            let mut w = [0; 8];
            let rest = src.get(p..).unwrap_or(&[]);
            let n = rest.len().min(8);
            w[..n].copy_from_slice(&rest[..n]);
            u64::from_be_bytes(w)
        }
        let p = self.at >> 3;
        let w = match self.src.get(p..p + 8) {
            Some(w) => u64::from_be_bytes(w.try_into().unwrap()),
            None => last(self.src, p),
        };
        w << (self.at & 7)
    }
}

/// The symbols of a chunk, in one stream or taking turns in two.
struct Streams<'a> {
    bits: [HighBits<'a>; 2],
    two: bool,
    fast_x86: bool,
}

type Lookup = [u16; huff::LUT_SIZE];

impl Streams<'_> {
    /// Reads symbols with the code that `table` is for.
    fn symbols(&mut self, table: &Lookup, out: &mut [u8]) {
        match (self.fast_x86, self.two) {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            (true, false) => unsafe { symbols_x86::<1>(&mut self.bits, table, out) },
            // SAFETY: as above.
            #[cfg(target_arch = "x86_64")]
            (true, true) => unsafe { symbols_x86::<2>(&mut self.bits, table, out) },
            (_, false) => symbols::<1>(&mut self.bits, table, out),
            (_, true) => symbols::<2>(&mut self.bits, table, out),
        }
    }

    /// Reads offsets: a symbol each and its extra bits.
    fn offsets(&mut self, table: &Lookup, syms: &mut [u8], offs: &mut [u32]) {
        match (self.fast_x86, self.two) {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            (true, false) => unsafe { symbol_offsets_x86::<1>(&mut self.bits, table, syms, offs) },
            // SAFETY: as above.
            #[cfg(target_arch = "x86_64")]
            (true, true) => unsafe { symbol_offsets_x86::<2>(&mut self.bits, table, syms, offs) },
            (_, false) => symbol_offsets::<1>(&mut self.bits, table, syms, offs),
            (_, true) => symbol_offsets::<2>(&mut self.bits, table, syms, offs),
        }
    }
}

/// [`symbols`] compiled for x86-64-v3.
///
/// # Safety
/// The CPU must have AVX2, BMI1 and BMI2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2")]
unsafe fn symbols_x86<const S: usize>(bits: &mut [HighBits; 2], table: &Lookup, out: &mut [u8]) {
    symbols::<S>(bits, table, out)
}

/// See [`Streams::symbols`].
#[inline(always)]
fn symbols<const S: usize>(bits: &mut [HighBits; 2], table: &Lookup, out: &mut [u8]) {
    /// How many of a stream are read at once: 55 bits.
    const AT_ONCE: usize = 5;
    let mut b = *bits;
    for some in out.chunks_mut(AT_ONCE * S) {
        let mut w = [0; S];
        for (w, b) in w.iter_mut().zip(&b) {
            *w = b.load();
        }
        for turn in some.chunks_mut(S) {
            for (k, s) in turn.iter_mut().enumerate() {
                let e = table[(w[k] >> (64 - huff::MAX_LEN)) as usize];
                *s = (e >> 8) as u8;
                // There is nothing between the length and the symbol.
                w[k] <<= e & 63;
                b[k].at += (e & 63) as usize;
            }
        }
    }
    *bits = b;
}

/// [`symbol_offsets`] compiled for x86-64-v3.
///
/// # Safety
/// The CPU must have AVX2, BMI1 and BMI2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2")]
unsafe fn symbol_offsets_x86<const S: usize>(
    bits: &mut [HighBits; 2],
    table: &Lookup,
    syms: &mut [u8],
    offs: &mut [u32],
) {
    symbol_offsets::<S>(bits, table, syms, offs)
}

/// See [`Streams::offsets`].
#[inline(always)]
fn symbol_offsets<const S: usize>(
    bits: &mut [HighBits; 2],
    table: &Lookup,
    syms: &mut [u8],
    offs: &mut [u32],
) {
    let mut b = *bits;
    let turns = syms.chunks_mut(S).zip(offs.chunks_mut(S));
    for (syms, offs) in turns {
        for (k, (s, off)) in syms.iter_mut().zip(offs).enumerate() {
            let w = b[k].load();
            let e = table[(w >> (64 - huff::MAX_LEN)) as usize];
            // For a symbol above the largest this is anything. It is refused later.
            let (len, sym) = (e as u32 & 63, e as u32 >> 8);
            let extra = sym >> 3;
            let x = (w << len) >> 1 >> (63 - extra);
            *s = sym as u8;
            *off = (8 << extra | (sym & 7))
                .wrapping_sub(7)
                .wrapping_add((x as u32) << 3);
            b[k].at += (len + extra) as usize;
        }
    }
    *bits = b;
}

/// Makes the output of a chunk, for a block that has got to `op` and `reps`. The
/// chunk must end before `out` does.
#[inline(always)]
fn make_chunk(
    (op, reps): (&mut usize, &mut [u32; 3]),
    fast_x86: bool,
    out: &mut [u8],
    c: &Chunk,
    offs: &mut Offsets,
    delta: bool,
    split: bool,
) -> Result<(), Error> {
    let mut part = State {
        end: out.len(),
        out,
        op: *op,
        reps: *reps,
    };
    let used = match (fast_x86, delta, split) {
        // SAFETY: `fast_x86` is set only on CPUs with these features.
        #[cfg(target_arch = "x86_64")]
        (true, false, false) => unsafe { run_x86::<false, false>(&mut part, c, offs) },
        // SAFETY: as above.
        #[cfg(target_arch = "x86_64")]
        (true, false, true) => unsafe { run_x86::<false, true>(&mut part, c, offs) },
        // SAFETY: as above.
        #[cfg(target_arch = "x86_64")]
        (true, true, false) => unsafe { run_x86::<true, false>(&mut part, c, offs) },
        // SAFETY: as above.
        #[cfg(target_arch = "x86_64")]
        (true, true, true) => unsafe { run_x86::<true, true>(&mut part, c, offs) },
        (_, false, false) => run::<Plain, false, false>(&mut part, c, offs),
        (_, false, true) => run::<Plain, false, true>(&mut part, c, offs),
        (_, true, false) => run::<Plain, true, false>(&mut part, c, offs),
        (_, true, true) => run::<Plain, true, true>(&mut part, c, offs),
    }?;
    let lits = c.lits.get(used..c.n_lits).ok_or(Error::Corrupt)?;
    part.last_literals(lits, delta)?;
    (*op, *reps) = (part.op, part.reps);
    Ok(())
}

/// How many new offsets and how many length bytes some commands take.
fn count(cmds: &[u8]) -> (usize, usize) {
    let (mut offs, mut lens) = (0, 0);
    for &c in cmds {
        offs += (c >= 3 << 6) as usize;
        lens += (c & 3 == 3) as usize + (c >> 2 & 15 == 15) as usize;
    }
    (offs, lens)
}

/// The literals of a chunk with [`SLACK`] more bytes that short copies may
/// read: `raw`, which ends at `src[p]`, or else those in `own`. Raw ones are
/// used in place, unless the input ends too soon after them.
pub(crate) fn with_slack<'a>(
    raw: Option<&[u8]>,
    own: &'a mut [u8],
    src: &'a [u8],
    p: usize,
) -> &'a [u8] {
    if let Some(raw) = raw {
        if let Some(lits) = src.get(p - raw.len()..p + SLACK) {
            return lits;
        }
        own[..raw.len()].copy_from_slice(raw);
    }
    own
}

/// Joins offset symbols with their extra bits, LSB-first in `src` from bit `at`
/// on, and moves that past them. There may be more in `src` than the bits. The
/// caller has to check that `at` ends up where they do.
pub(crate) fn offsets(
    fast_x86: bool,
    high: bool,
    offs: &mut [u32],
    syms: &[u8],
    src: &[u8],
    at: &mut usize,
) {
    match (fast_x86, high) {
        // SAFETY: `fast_x86` is set only on CPUs with these features.
        #[cfg(target_arch = "x86_64")]
        (true, false) => unsafe { read_offsets_x86::<false>(offs, syms, src, at) },
        // SAFETY: as above.
        #[cfg(target_arch = "x86_64")]
        (true, true) => unsafe { read_offsets_x86::<true>(offs, syms, src, at) },
        (_, false) => read_offsets::<false>(offs, syms, src, at),
        (_, true) => read_offsets::<true>(offs, syms, src, at),
    }
}

#[inline(always)]
fn read_offsets<const HIGH: bool>(offs: &mut [u32], syms: &[u8], src: &[u8], bit: &mut usize) {
    let (table, shift) = match HIGH {
        true => (&OFFSETS_HIGH, 0),
        false => (&OFFSETS, 3),
    };
    let mut at = *bit;
    // While a word can be loaded from every byte the next four offsets touch.
    let safe = (src.len() as isize - 8 - 3 * 8) * 8;
    let mut i = 0;
    while i + 4 <= syms.len() && (at as isize) < safe {
        for j in i..i + 4 {
            let t = table[syms[j] as usize];
            let bits = (t >> 32) as u32;
            // SAFETY: `at` was below `safe`, and each of the up to three
            // offsets before this one moved it by at most 64 bits.
            let w = unsafe {
                debug_assert!((at >> 3) + 8 <= src.len());
                u64::from_le(src.as_ptr().add(at >> 3).cast::<u64>().read_unaligned())
            };
            let x = w >> (at & 7) & ((1u64 << (bits & 63)) - 1);
            offs[j] = t as u32 + ((x as u32) << shift);
            at += bits as usize;
        }
        i += 4;
    }
    for (o, &s) in offs[i..].iter_mut().zip(&syms[i..]) {
        let t = table[s as usize];
        let bits = (t >> 32) as u32;
        let mut b = [0; 8];
        let rest = src.get(at >> 3..).unwrap_or(&[]);
        let k = rest.len().min(8);
        b[..k].copy_from_slice(&rest[..k]);
        let x = u64::from_le_bytes(b) >> (at & 7) & ((1u64 << (bits & 63)) - 1);
        *o = (t as u32).wrapping_add((x as u32) << shift);
        at += bits as usize;
    }
    // A symbol that does not exist counts 64 bits and has a base of 0, so
    // its offset is refused when it is used, or it makes the count wrong.
    *bit = at;
}

/// [`read_offsets`] compiled for x86-64-v3.
///
/// # Safety
/// The CPU must have AVX2, BMI1 and BMI2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2")]
unsafe fn read_offsets_x86<const HIGH: bool>(
    offs: &mut [u32],
    syms: &[u8],
    src: &[u8],
    at: &mut usize,
) {
    read_offsets::<HIGH>(offs, syms, src, at)
}

impl State<'_> {
    /// Copies the literals that end a chunk.
    fn last_literals(&mut self, lits: &[u8], delta: bool) -> Result<(), Error> {
        let to = self
            .out
            .get_mut(self.op..self.op + lits.len())
            .ok_or(Error::Corrupt)?;
        if delta {
            copy_delta(self.out, self.op, self.reps[0] as usize, lits);
        } else {
            to.copy_from_slice(lits);
        }
        self.op += lits.len();
        Ok(())
    }

    /// One sequence with every byte checked, for the ends of the buffers.
    #[cold]
    fn careful(
        &mut self,
        lits: &[u8],
        ll: usize,
        ml: usize,
        off: usize,
        delta: bool,
        last: usize,
    ) -> Result<(), Error> {
        let lits = lits.get(..ll).ok_or(Error::Corrupt)?;
        let mid = self.op + ll;
        let end = mid + ml;
        if end > self.out.len() || off == 0 || off > mid {
            return Err(Error::Corrupt);
        }
        if delta {
            copy_delta(self.out, self.op, last, lits);
        } else {
            self.out[self.op..mid].copy_from_slice(lits);
        }
        repeat(self.out, mid, end, off);
        self.op = end;
        Ok(())
    }
}

/// Fills `out[at..end]` with what is `off` bytes back.
pub(crate) fn repeat(out: &mut [u8], mut at: usize, end: usize, off: usize) {
    // What is there from `from` on repeats, so each copy can take all of it
    // and doubles it. A run may go on for the whole block.
    let from = at - off;
    while at < end {
        let n = (at - from).min(end - at);
        out.copy_within(from..from + n, at);
        at += n;
    }
}

/// Turns the delta literals in `out[from..to]` into what they stand for, against
/// the bytes `off` back.
fn undo_delta(out: &mut [u8], from: usize, to: usize, off: usize) {
    for i in from.max(off)..to {
        out[i] = out[i].wrapping_add(out[i - off]);
    }
}

/// Writes delta literals at `op`, against the bytes `off` back.
fn copy_delta(out: &mut [u8], op: usize, off: usize, lits: &[u8]) {
    for (i, &l) in lits.iter().enumerate() {
        let i = op + i;
        out[i] = l.wrapping_add(if i >= off { out[i - off] } else { 0 });
    }
}

/// The parts of the decoder that have a version for newer CPUs.
pub(crate) trait Kernel {
    /// Unpacks `cmds`, at most [`BATCH`], into `b`. `MIN` is the shortest
    /// match there is. With `SPLIT`, the length bytes of literals are in
    /// `Chunk::runs`.
    fn unpack<const MIN: u32, const SPLIT: bool>(
        cmds: &[u8],
        c: &Chunk,
        at: &mut Cursor,
        b: &mut Batch,
    ) -> Result<(), Error>;

    /// Repeats the `off`-byte pattern before `dst`, for `off` below 16, until
    /// `n` bytes are written; up to 15 more may be.
    ///
    /// # Safety
    /// `dst - off` to `dst + n + 16` must be valid.
    unsafe fn repeat(dst: *mut u8, off: usize, n: usize);
}

/// Reads the length for a length byte of at least [`LONG`] and puts it, plus
/// `base`, in `big`.
#[cold]
fn unpack_long(
    byte: u32,
    base: u32,
    longs: &mut &[u8],
    big: &mut [u32],
    n_big: &mut usize,
) -> Result<(), Error> {
    // No block is this long. Refusing it here keeps sums of lengths far from
    // overflow.
    const TOO_LONG: u32 = 1 << 28;
    let v = long_length(byte, longs).ok_or(Error::Corrupt)?;
    if v >= TOO_LONG {
        return Err(Error::Corrupt);
    }
    big[*n_big] = v + base;
    *n_big += 1;
    Ok(())
}

/// Unpacks sequences `from..` of a batch one at a time.
#[inline(always)]
fn unpack_from<const MIN: u32, const SPLIT: bool>(
    cmds: &[u8],
    from: usize,
    c: &Chunk,
    at: &mut Cursor,
    b: &mut Batch,
    n_big: &mut usize,
) -> Result<(), Error> {
    // One is read even if there are no more. Taking more than there are makes
    // the count wrong.
    let byte = |lens: &[u8], at: usize| lens.get(at).copied().unwrap_or(0);
    for (i, &cmd) in cmds.iter().enumerate().skip(from) {
        let t = COMMANDS[cmd as usize];
        let (runs, next) = match SPLIT {
            true => (c.runs, &mut at.runs_at),
            false => (c.lens, &mut at.lens_at),
        };
        let x = byte(runs, *next) & (t >> 16) as u8;
        *next += (t >> 32) as usize & 1;
        let y = byte(c.lens, at.lens_at) & (t >> 24) as u8;
        at.lens_at += (t >> 40) as usize & 1;
        let ml = (t >> 8) as u8 + MIN as u8;
        b.len[i] = [(t as u8).wrapping_add(x), ml.wrapping_add(y)];
        if x as u32 >= LONG {
            unpack_long(x as u32, LL_MORE, &mut at.longs, &mut b.big, n_big)?;
            b.len[i][0] = BIG;
        }
        if y as u32 >= LONG {
            let base = ML_MORE + MIN;
            unpack_long(y as u32, base, &mut at.longs, &mut b.big, n_big)?;
            b.len[i][1] = BIG;
        }
        let [p, q, r] = at.reps;
        let new = c.offs[at.offs_at];
        at.offs_at += (t >> 48) as usize;
        at.reps = match cmd >> 6 {
            0 => [p, q, r],
            1 => [q, p, r],
            2 => [r, p, q],
            _ => [new, p, q],
        };
        b.off[i] = at.reps[0];
    }
    Ok(())
}

pub(crate) struct Plain;

impl Kernel for Plain {
    fn unpack<const MIN: u32, const SPLIT: bool>(
        cmds: &[u8],
        c: &Chunk,
        at: &mut Cursor,
        b: &mut Batch,
    ) -> Result<(), Error> {
        unpack_from::<MIN, SPLIT>(cmds, 0, c, at, b, &mut 0)
    }

    #[inline(always)]
    unsafe fn repeat(dst: *mut u8, off: usize, n: usize) {
        // SAFETY: the caller vouches for the range.
        unsafe {
            for i in 0..n {
                *dst.add(i) = *dst.add(i).sub(off);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    /// Kernel for x86-64-v3. Its methods are only for code compiled for that.
    pub(crate) struct V3;

    /// Byte shuffles that repeat the first `off` bytes, and how far to step to
    /// keep the pattern in phase.
    static REPEAT: ([[u8; 16]; 16], [u8; 16]) = {
        let mut m = [[0; 16]; 16];
        let mut step = [16; 16];
        let mut off = 1;
        while off < 16 {
            let mut i = 0;
            while i < 16 {
                m[off][i] = (i % off) as u8;
                i += 1;
            }
            step[off] = (16 - 16 % off) as u8;
            off += 1;
        }
        (m, step)
    };

    /// For the offset kinds of four sequences, two bits each: which of the
    /// three recent offsets (0 to 2) or next four new ones (3 to 6) ends up in
    /// each place of the recent list (bytes 0 to 2) and as each sequence's
    /// offset (bytes 4 to 7).
    static TAKE4: [[u8; 8]; 256] = {
        let mut t = [[0; 8]; 256];
        let mut kinds = 0;
        while kinds < 256 {
            let mut r = [0u8, 1, 2];
            let mut new = 3;
            let mut i = 0;
            while i < 4 {
                r = match kinds >> (2 * i) & 3 {
                    0 => r,
                    1 => [r[1], r[0], r[2]],
                    2 => [r[2], r[0], r[1]],
                    _ => {
                        new += 1;
                        [new - 1, r[0], r[1]]
                    }
                };
                t[kinds][4 + i] = r[0];
                i += 1;
            }
            t[kinds][0] = r[0];
            t[kinds][1] = r[1];
            t[kinds][2] = r[2];
            kinds += 1;
        }
        t
    };

    impl Kernel for V3 {
        /// Works on four sequences at a time: PDEP drops the length bytes into
        /// the places that take one, and one table lookup and shuffle update
        /// the recent offsets.
        #[inline(always)]
        fn unpack<const MIN: u32, const SPLIT: bool>(
            cmds: &[u8],
            c: &Chunk,
            at: &mut Cursor,
            b: &mut Batch,
        ) -> Result<(), Error> {
            /// Multiplies a 16-bit pattern into all four lanes.
            const LANES: u64 = 0x0001_0001_0001_0001;
            const LOW3: i32 = 0b111;
            /// The bytes of literal counts.
            const COUNTS: u64 = 0xff * LANES;
            let n = cmds.len();
            let mut n_big = 0;
            let mut i = 0;
            // The four sequences read 8 length bytes and 5 offsets past the
            // current ones at most, and three offsets before them.
            let whole = |at: &Cursor| {
                at.offs_at >= 3
                    && at.offs_at + 5 <= c.offs.len()
                    && at.lens_at + 8 <= c.lens.len()
                    && (!SPLIT || at.runs_at + 8 <= c.runs.len())
            };
            // The vector code looks three offsets back: get past the start.
            while i < n && at.offs_at < 3 {
                let to = (i + 1).min(n);
                unpack_from::<MIN, SPLIT>(&cmds[..to], i, c, at, b, &mut n_big)?;
                i = to;
            }
            // SAFETY: only used in code compiled for x86-64-v3. `i + 4 <= n`
            // keeps the command loads and batch stores in bounds, and `whole`
            // the others.
            unsafe {
                let mut reps = _mm256_castsi128_si256(_mm_setr_epi32(
                    at.reps[0] as i32,
                    at.reps[1] as i32,
                    at.reps[2] as i32,
                    0,
                ));
                while i + 4 <= n && whole(at) {
                    let four = cmds.as_ptr().add(i).cast::<u32>().read_unaligned();
                    // A byte for each literal count and match length; the
                    // kinds land above and are dropped.
                    let len = _pdep_u64(four as u64, 0xcf03 * LANES) & (0x0f03 * LANES);
                    // 1 in each byte whose field is all ones.
                    let more = (len + 0x0101 * LANES) >> 2 & LANES
                        | ((len + 0x0101 * LANES) >> 4) & (0x0100 * LANES);
                    let bytes = c.lens.as_ptr().add(at.lens_at).cast::<u64>();
                    let start = (at.runs_at, at.lens_at);
                    let mut x;
                    if SPLIT {
                        let counts = c.runs.as_ptr().add(at.runs_at).cast::<u64>();
                        x = _pdep_u64(counts.read_unaligned(), (more * 255) & COUNTS)
                            | _pdep_u64(bytes.read_unaligned(), (more * 255) & !COUNTS);
                        at.runs_at += (more & COUNTS).count_ones() as usize;
                        at.lens_at += (more & !COUNTS).count_ones() as usize;
                    } else {
                        x = _pdep_u64(bytes.read_unaligned(), more * 255);
                        at.lens_at += more.count_ones() as usize;
                    }
                    let long = x & x << 1 & x << 2 & (0x8080 * LANES);
                    x &= !((long >> 7) * 255);
                    let mut len = len + ((MIN as u64) << 8) * LANES + x;
                    if long != 0 {
                        // The bytes were consumed in this order.
                        let mut left = long;
                        while left != 0 {
                            let j = left.trailing_zeros() / 8;
                            let before = more & ((1 << (8 * j)) - 1);
                            let nth = |of: u64| (before & of).count_ones() as usize;
                            let base = if j & 1 == 0 { LL_MORE } else { ML_MORE + MIN };
                            let byte = match (SPLIT, j & 1) {
                                (true, 0) => c.runs[start.0 + nth(COUNTS)],
                                (true, _) => c.lens[start.1 + nth(!COUNTS)],
                                _ => c.lens[start.1 + nth(!0)],
                            } as u32;
                            unpack_long(byte, base, &mut at.longs, &mut b.big, &mut n_big)?;
                            len |= (BIG as u64) << (8 * j);
                            left &= left - 1;
                        }
                    }
                    b.len.as_mut_ptr().add(i).cast::<u64>().write_unaligned(len);
                    let kinds = _pext_u32(four, 0xc0c0_c0c0) as usize;
                    let new = _mm256_loadu_si256(c.offs.as_ptr().add(at.offs_at - 3).cast());
                    let all = _mm256_blend_epi32::<LOW3>(new, reps);
                    let take = _mm256_cvtepu8_epi32(_mm_loadl_epi64(TAKE4[kinds].as_ptr().cast()));
                    reps = _mm256_permutevar8x32_epi32(all, take);
                    _mm_storeu_si128(
                        b.off.as_mut_ptr().add(i).cast(),
                        _mm256_extracti128_si256::<1>(reps),
                    );
                    at.offs_at += (kinds & kinds >> 1 & 0x55).count_ones() as usize;
                    i += 4;
                }
                let r = _mm256_castsi256_si128(reps);
                at.reps = [
                    _mm_cvtsi128_si32(r) as u32,
                    _mm_extract_epi32::<1>(r) as u32,
                    _mm_extract_epi32::<2>(r) as u32,
                ];
            }
            unpack_from::<MIN, SPLIT>(cmds, i, c, at, b, &mut n_big)
        }

        #[inline(always)]
        unsafe fn repeat(dst: *mut u8, off: usize, n: usize) {
            // SAFETY: the caller vouches for the range; the load reads 16
            // bytes from `dst - off`, of which only the first `off` are used.
            unsafe {
                let v = _mm_loadu_si128(dst.sub(off).cast());
                let v = _mm_shuffle_epi8(v, _mm_loadu_si128(REPEAT.0[off & 15].as_ptr().cast()));
                let step = REPEAT.1[off & 15] as usize;
                let mut i = 0;
                while i < n {
                    _mm_storeu_si128(dst.add(i).cast(), v);
                    i += step;
                }
            }
        }
    }
}

/// [`run`] compiled for x86-64-v3.
///
/// # Safety
/// The CPU must have AVX2, BMI1 and BMI2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2")]
unsafe fn run_x86<const DELTA: bool, const SPLIT: bool>(
    st: &mut State,
    c: &Chunk,
    offs: &mut Offsets,
) -> Result<usize, Error> {
    run::<x86::V3, DELTA, SPLIT>(st, c, offs)
}

/// Copies 16 bytes.
///
/// # Safety
/// Both ranges must be valid.
#[inline(always)]
pub(crate) unsafe fn copy16(from: *const u8, to: *mut u8) {
    // SAFETY: the caller vouches for both; a u128 is read whole, then
    // written, so overlap is fine.
    unsafe {
        to.cast::<u128>()
            .write_unaligned(from.cast::<u128>().read_unaligned())
    }
}

/// Adds the 16 bytes at `base` to those at `from` and writes them to `to`.
///
/// # Safety
/// All three ranges must be valid.
#[inline(always)]
unsafe fn add16(from: *const u8, base: *const u8, to: *mut u8) {
    // SAFETY: the caller vouches for the ranges.
    unsafe {
        let a = from.cast::<[u8; 16]>().read_unaligned();
        let b = base.cast::<[u8; 16]>().read_unaligned();
        let mut c = [0; 16];
        for i in 0..16 {
            c[i] = a[i].wrapping_add(b[i]);
        }
        to.cast::<[u8; 16]>().write_unaligned(c);
    }
}

/// Writes `n` delta literals to `to`, against the bytes `off` back. Up to 15
/// more may be read and written, and at least 16 are.
///
/// # Safety
/// `from` must be valid for `n + 15` bytes and `to` for as many, with `off`
/// before it.
#[inline(always)]
pub(crate) unsafe fn copy_deltas(from: *const u8, to: *mut u8, n: usize, off: usize) {
    // SAFETY: the caller vouches for the ranges.
    unsafe {
        let back = to.sub(off);
        if off >= 16 {
            let mut i = 0;
            loop {
                add16(from.add(i), back.add(i), to.add(i));
                i += 16;
                if i >= n {
                    break;
                }
            }
        } else {
            for i in 0..n {
                *to.add(i) = (*from.add(i)).wrapping_add(*back.add(i));
            }
        }
    }
}

/// Copies `n` bytes to `to` from `off` back. Up to 31 more may be written, and
/// at least 32 are if `off` is 16 or more.
///
/// # Safety
/// `to - off` to `to + n + 31` must be valid and `off` not 0.
#[inline(always)]
pub(crate) unsafe fn copy_match<K: Kernel>(to: *mut u8, off: usize, n: usize) {
    // SAFETY: the caller vouches for the range.
    unsafe {
        if off >= 16 {
            let from = to.sub(off).cast_const();
            copy16(from, to);
            copy16(from.add(16), to.add(16));
            if n > 32 {
                let mut i = 32;
                loop {
                    will_write(to.wrapping_add(WRITE_AHEAD + i));
                    copy16(from.add(i), to.add(i));
                    copy16(from.add(i + 16), to.add(i + 16));
                    i += 32;
                    if i >= n {
                        break;
                    }
                }
            }
        } else {
            K::repeat(to, off, n);
        }
    }
}

/// [`copy_match`] with 64 bytes at a time, of which up to 63 are too many.
/// That costs a little, but where matches are often longer than 32 bytes it
/// saves a branch that is hard to foresee.
///
/// # Safety
/// `to - off` to `to + n + 63` must be valid and `off` not 0.
#[inline(always)]
unsafe fn copy_wide<K: Kernel>(to: *mut u8, off: usize, n: usize) {
    // SAFETY: the caller vouches for the range.
    unsafe {
        if off >= 16 {
            let from = to.sub(off).cast_const();
            let mut i = 0;
            loop {
                for k in [0, 16, 32, 48] {
                    copy16(from.add(i + k), to.add(i + k));
                }
                i += 64;
                if i >= n {
                    break;
                }
                will_write(to.wrapping_add(WRITE_AHEAD + i));
            }
        } else {
            K::repeat(to, off, n);
        }
    }
}

/// Runs a chunk's sequences and returns how many literals they used.
#[inline(always)]
fn run<K: Kernel, const DELTA: bool, const SPLIT: bool>(
    st: &mut State,
    c: &Chunk,
    offs: &mut Offsets,
) -> Result<usize, Error> {
    // On the stack this takes one register less.
    let b = &mut Batch::new();
    let mut at = Cursor {
        lens_at: 0,
        runs_at: 0,
        offs_at: 3,
        longs: c.longs,
        reps: st.reps,
    };
    let mut lp = 0;
    let mut n_offs = 0;
    let lits_end = c.lits_end();
    for cmds in c.cmds.chunks(BATCH) {
        let last = at.reps[0] as usize;
        at.offs_at = offs.fill(at.offs_at)?;
        n_offs -= at.offs_at as isize;
        let part = Chunk {
            offs: &offs.list[..],
            ..*c
        };
        K::unpack::<{ MIN_MATCH as u32 }, SPLIT>(cmds, &part, &mut at, b)?;
        n_offs += at.offs_at as isize;
        // Checking a whole batch at once costs next to nothing, and nearly
        // all of them pass.
        let n = cmds.len();
        let sums = b.sums(n);
        let room = st.out.len().saturating_sub(OUT_SLACK);
        // Long lengths are in the list, not in the totals.
        let long = b.long(&sums);
        let sure = st.op + sums.total + long <= room
            && lp + sums.lits + long + SLACK <= lits_end
            && sums.nearest > 0
            && sums.farthest as usize <= st.op
            && last <= st.op;
        let wide = sums.wide > n / 4;
        lp = match (sure, sums.big > 0, wide) {
            (true, false, false) => {
                copy_batch::<K, DELTA, true, false, false>(st, c, b, n, lp, last)
            }
            (true, false, true) => copy_batch::<K, DELTA, true, false, true>(st, c, b, n, lp, last),
            (true, true, _) => copy_batch::<K, DELTA, true, true, true>(st, c, b, n, lp, last),
            (false, _, _) => copy_batch::<K, DELTA, false, true, false>(st, c, b, n, lp, last),
        }?;
    }
    st.reps = at.reps;
    if (at.lens_at, at.runs_at) != (c.n_lens, c.n_runs)
        || n_offs != c.n_offs as isize
        || !at.longs.is_empty()
    {
        return Err(Error::Corrupt);
    }
    Ok(lp)
}

/// Runs the first `n` sequences of a batch. `lp` literals are used already
/// and `last` is the offset before the batch. With `SURE`, the batch was found
/// to have no long lengths and to stay clear of the ends of all buffers.
/// Returns the new `lp`. With `WIDE`, matches are copied 64 bytes at a time.
#[inline(always)]
fn copy_batch<
    K: Kernel,
    const DELTA: bool,
    const SURE: bool,
    const LONG: bool,
    const WIDE: bool,
>(
    st: &mut State,
    c: &Chunk,
    b: &Batch,
    n: usize,
    mut lp: usize,
    mut last: usize,
) -> Result<usize, Error> {
    // A sequence that ends by here may write OUT_SLACK bytes too many.
    let fast_out = st.out.len().saturating_sub(OUT_SLACK);
    let lits_end = c.lits_end();
    let mut op = st.op;
    let mut base = st.out.as_mut_ptr();
    let lits = c.lits.as_ptr();
    let mut bigs = b.big.iter();
    for i in 0..n {
        let [ll, ml] = b.len[i];
        let (mut ll, mut ml) = (ll as usize, ml as usize);
        let off = b.off[i] as usize;
        if LONG && ll.max(ml) == BIG as usize {
            if ll == BIG as usize {
                ll = *bigs.next().ok_or(Error::Corrupt)? as usize;
            }
            if ml == BIG as usize {
                ml = *bigs.next().ok_or(Error::Corrupt)? as usize;
            }
        }
        let mid = op + ll;
        let end = mid + ml;
        if !SURE && (end > fast_out || lp + ll + SLACK > lits_end || (DELTA && op < last)) {
            st.op = op;
            let rest = c.lits.get(lp..c.n_lits).ok_or(Error::Corrupt)?;
            st.careful(rest, ll, ml, off, DELTA, last)?;
            base = st.out.as_mut_ptr();
            op = end;
            lp += ll;
            last = off;
            continue;
        }
        if !SURE && off.wrapping_sub(1) >= mid {
            return Err(Error::Corrupt);
        }
        debug_assert!(lp + ll + 32 <= c.lits.len());
        // SAFETY: `end + OUT_SLACK <= out.len()`, copies below write at most
        // as much past `mid` or `end`, and `off <= mid`. Literal reads end
        // at most 32 bytes past `lp + ll`, where SLACK bytes are readable.
        unsafe {
            let from = lits.add(lp);
            let to = base.add(op);
            will_write(to.wrapping_add(WRITE_AHEAD));
            if DELTA {
                copy_deltas(from, to, ll, last);
            } else {
                // More than 16 are common enough to be hard to foresee.
                copy32(from, to);
                if ll > 32 {
                    let mut i = 32;
                    loop {
                        copy32(from.add(i), to.add(i));
                        i += 32;
                        if i >= ll {
                            break;
                        }
                    }
                }
            }
            match WIDE {
                true => copy_wide::<K>(base.add(mid), off, ml),
                false => copy_match::<K>(base.add(mid), off, ml),
            }
        }
        op = end;
        lp += ll;
        last = off;
    }
    st.op = op;
    Ok(lp)
}
