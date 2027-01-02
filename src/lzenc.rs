//! Encoder for the LZ engine: gathers sequences and writes chunks. The match
//! finders that feed it are in `parse`; see `lz` for the format.

use crate::dict;
use crate::fixed::{self, FIXED};
use crate::huff;
use crate::learnt;
use crate::lz::*;
use crate::parse::{self, Parser};
use crate::varint;
use std::ops::Range;

/// Compresses blocks. Keep one per thread to reuse its tables.
pub(crate) struct Encoder {
    parser: Parser,
    chunks: Chunks,
    fast_x86: bool,
}

impl Encoder {
    /// An encoder for a level from 2 to [`parse::MAX_LEVEL`]; others are
    /// clamped.
    pub(crate) fn new(level: u32) -> Self {
        Encoder {
            parser: Parser::new(level),
            chunks: Chunks::new(parse::style(level)),
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.fast_x86 = false;
        self.chunks.fast_x86 = false;
        self.parser = self.parser.plain();
        self
    }

    /// How many bytes of the last block, which came after the dictionary, were
    /// copied from there. Only the highest level counts them.
    pub(crate) fn borrowed(&self) -> usize {
        self.chunks.borrowed
    }

    /// Appends the coded block for `src[from..]` to `dst`. What is before that is
    /// nothing or the dictionary. Returns false, leaving `dst` as it was, if the
    /// block would take `max` bytes or more. Asks for room for no more than that.
    pub(crate) fn encode(
        &mut self,
        dst: &mut Vec<u8>,
        src: &[u8],
        from: usize,
        max: usize,
    ) -> bool {
        self.encode_block(dst, src, from..src.len(), max)
    }

    /// The same for a block with what it may refer to, where `text` has at least
    /// [`parse::ROOM`] bytes more after it. What these are does not matter.
    pub(crate) fn encode_with_room(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
        max: usize,
    ) -> bool {
        assert!(text.len() - block.end >= parse::ROOM);
        self.encode_block(dst, text, block, max)
    }

    fn encode_block(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
        max: usize,
    ) -> bool {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.encode_x86(dst, text, block, max) },
            _ => self.encode_any(dst, text, block, max),
        }
    }

    /// [`encode_any`](Self::encode_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn encode_x86(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
        max: usize,
    ) -> bool {
        self.encode_any(dst, text, block, max)
    }

    #[inline(always)]
    fn encode_any(
        &mut self,
        dst: &mut Vec<u8>,
        text: &[u8],
        block: Range<usize>,
        max: usize,
    ) -> bool {
        let start = dst.len();
        self.chunks.begin(block.start, block.end, start + max);
        let mut out = Sink {
            c: &mut self.chunks,
            src: &text[..block.end],
            text,
            dst,
        };
        self.parser.run(&mut out);
        out.finish();
        if self.chunks.full || dst.len() >= start + max {
            dst.truncate(start);
            return false;
        }
        true
    }
}

/// How a level writes its chunks.
#[derive(Clone, Copy)]
pub(crate) struct Style {
    /// How many literals and sequences a chunk holds at most. It ends early where
    /// that is too little.
    pub(crate) lits: usize,
    pub(crate) seqs: usize,
    /// Sections are coded only if that saves over `len >> min_gain` bytes.
    pub(crate) min_gain: u32,
    /// Try delta literals.
    pub(crate) delta: bool,
    /// Fit the codes of long sections to a sample, and do without a code that
    /// saves next to nothing.
    pub(crate) quick: bool,
    /// Put the lengths of literals in a section of their own.
    pub(crate) split: bool,
    /// Give literals codes by the byte before them where that pays.
    pub(crate) after: bool,
    /// Try offset symbols with the high bits.
    pub(crate) high: bool,
}

/// The chunk being gathered. Its buffers never grow.
pub(crate) struct Chunks {
    style: Style,
    /// What a chunk of this style may hold.
    max_lits: usize,
    max_seqs: usize,
    /// For literals, commands, lengths, offset symbols and the lengths of literals
    /// where those are on their own.
    codes: [huff::Encoder; 5],
    /// If the style has such codes.
    after: Option<Box<huff::AfterEncoder>>,
    lits: Box<[u8]>,
    n_lits: usize,
    /// The literals as deltas, if the style tries them.
    deltas: Box<[u8]>,
    cmds: Box<[u8]>,
    n_seqs: usize,
    lens: Box<[u8]>,
    n_lens: usize,
    offs: Box<[u32]>,
    n_offs: usize,
    longs: Vec<u8>,
    off_syms: Vec<u8>,
    bits: Vec<u8>,
    /// The same with the high bits in the symbols, if the style tries that.
    high_syms: Vec<u8>,
    high_bits: Vec<u8>,
    /// The length bytes of literals, if the style splits them off.
    runs: Box<[u8]>,
    /// What the length of the output must stay below, and whether it cannot.
    end: usize,
    full: bool,
    /// What blocks that follow each other have learnt. Other blocks have none.
    learnt: Option<Box<learnt::Encoder>>,
    /// The length of the input.
    len: usize,
    reps: [u32; 3],
    /// See [`Encoder::borrowed`].
    borrowed: usize,
    /// Input position after the last sequence, and where the chunk began.
    at: usize,
    from: usize,
    fast_x86: bool,
}

const SLACK: usize = 32;
/// Fewer lengths than this stay in one section.
const SPLIT_FROM: usize = 256;

impl Chunks {
    fn new(style: Style) -> Self {
        let (max_lits, max_seqs) = (style.lits, style.seqs);
        let [a, b, c, d] = FIXED.each_ref().map(huff::Encoder::with_fixed);
        // A length byte stands for three literals and a match at least, or for
        // a match of 18. The last sequence may go on past the chunk's end. One
        // more byte is written ahead of time.
        let max_lens = MAX_LITS / 6 + 4;
        // A length that takes long length bytes, up to four, needs 224 raw
        // bytes, except in the last sequence.
        let longs = 4 * (CHUNK / LONG as usize + 2);
        Chunks {
            max_lits,
            max_seqs,
            style,
            codes: [a, b, c, d, huff::Encoder::default()],
            after: style.after.then(Default::default),
            lits: vec![0; max_lits + SLACK].into(),
            n_lits: 0,
            deltas: vec![0; if style.delta { max_lits + SLACK } else { 0 }].into(),
            cmds: vec![0; max_seqs].into(),
            n_seqs: 0,
            lens: vec![0; max_lens].into(),
            n_lens: 0,
            offs: vec![0; max_seqs].into(),
            n_offs: 0,
            longs: Vec::with_capacity(longs),
            off_syms: Vec::with_capacity(max_seqs),
            bits: Vec::with_capacity(3 * max_seqs + 16),
            high_syms: Vec::with_capacity(if style.high { max_seqs } else { 0 }),
            high_bits: Vec::with_capacity(if style.high { 3 * max_seqs + 16 } else { 0 }),
            runs: vec![0; if style.split { max_seqs + 1 } else { 0 }].into(),
            end: 0,
            full: false,
            learnt: None,
            len: 0,
            reps: FIRST_REPS,
            borrowed: 0,
            at: 0,
            from: 0,
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    /// Starts a block that goes from `from` to `len`. The output must stay shorter
    /// than `end`.
    fn begin(&mut self, from: usize, len: usize, end: usize) {
        for c in &mut self.codes {
            c.reset();
        }
        for (c, fixed) in self.codes.iter_mut().zip(fixed::codes(from)) {
            c.use_fixed(fixed);
        }
        if let Some(l) = &mut self.learnt {
            // The block before may have come to nothing.
            l.forget();
        }
        self.clear();
        (self.len, self.end, self.full) = (len, end, false);
        self.reps = FIRST_REPS;
        self.borrowed = 0;
        self.at = from;
        self.from = from;
    }

    fn clear(&mut self) {
        self.n_lits = 0;
        self.n_seqs = 0;
        self.n_offs = 0;
        self.n_lens = 0;
        self.longs.clear();
        self.from = self.at;
    }

    /// Appends a length byte for `v - min` if `v >= min`.
    #[inline(always)]
    fn push_len(&mut self, v: u32, min: u32) {
        // Written always and kept only if needed: whether a length byte
        // follows is hard to predict.
        let x = v.wrapping_sub(min);
        self.lens[self.n_lens] = x as u8;
        self.n_lens += (v >= min) as usize;
        if v >= min + LONG {
            self.lens[self.n_lens - 1] = self.long_len(x);
        }
    }

    /// Adds the bytes after a long length's first, and returns that one.
    #[cold]
    fn long_len(&mut self, x: u32) -> u8 {
        let (b, more, n) = split_long(x);
        self.longs.extend_from_slice(&more[..n]);
        b
    }

    /// Ends the chunk and appends it to `dst`, unless that is `full`.
    #[inline(never)]
    fn write(&mut self, dst: &mut Vec<u8>) {
        let all = Mark {
            lits: self.n_lits,
            seqs: self.n_seqs,
            lens: self.n_lens,
            offs: self.n_offs,
            longs: self.longs.len(),
            raw: self.at - self.from,
        };
        if all.fits(&Mark::default(), self.len - self.from) {
            self.write_part(dst, Mark::default(), all);
        } else {
            self.write_parts(dst, all);
        }
        self.clear();
    }

    /// Writes a chunk near the end of the block as several, each of which the
    /// decoder has room for.
    #[cold]
    fn write_parts(&mut self, dst: &mut Vec<u8>, all: Mark) {
        let len = self.len - self.from;
        let (mut start, mut at) = (Mark::default(), Mark::default());
        while at.seqs < all.seqs {
            let mut next = at;
            let cmd = self.cmds[at.seqs] as u32;
            let (mut ll, mut ml) = (cmd & 3, cmd >> 2 & 15);
            let (lens, longs) = (&self.lens, &self.longs);
            let more = |next: &mut Mark| {
                let b = lens[next.lens] as u32;
                next.lens += 1;
                let mut rest = &longs[next.longs..];
                let v = if b < LONG {
                    b
                } else {
                    long_length(b, &mut rest).expect("as written")
                };
                next.longs = longs.len() - rest.len();
                v
            };
            if ll == LL_MORE {
                ll += more(&mut next);
            }
            let literals = Mark {
                lits: at.lits + ll as usize,
                raw: at.raw + ll as usize,
                ..next
            };
            if ml == ML_MORE {
                ml += more(&mut next);
            }
            next.lits += ll as usize;
            next.raw += ll as usize + ml as usize + MIN_MATCH;
            next.seqs += 1;
            next.offs += (cmd >> 6 == 3) as usize;
            if next.fits(&start, len) {
                at = next;
            } else if start.seqs < at.seqs {
                self.write_part(dst, start, at);
                start = at;
            } else {
                // A run of literals that is too long on its own.
                let end = Mark {
                    lits: literals.lits,
                    raw: literals.raw,
                    ..at
                };
                self.write_part(dst, at, end);
                self.cmds[at.seqs] &= !3;
                (start, at) = (literals, literals);
            }
        }
        if !all.fits(&start, len) {
            self.write_part(dst, start, at);
            start = at;
        }
        self.write_part(dst, start, all);
    }

    /// Writes what is between two places as a chunk.
    fn write_part(&mut self, dst: &mut Vec<u8>, from: Mark, to: Mark) {
        if self.full {
            return;
        }
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.write_x86(dst, from, to) },
            // SAFETY: this asks nothing of the CPU.
            _ => unsafe { self.write_any::<false>(dst, from, to) },
        }
    }

    /// [`write_any`](Self::write_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn write_x86(&mut self, dst: &mut Vec<u8>, from: Mark, to: Mark) {
        // SAFETY: as the caller promises.
        unsafe { self.write_any::<true>(dst, from, to) }
    }

    /// # Safety
    /// With `V3`, the CPU must have AVX2.
    #[inline(always)]
    unsafe fn write_any<const V3: bool>(&mut self, dst: &mut Vec<u8>, from: Mark, to: Mark) {
        let lits = &self.lits[from.lits..to.lits];
        let cmds = &self.cmds[from.seqs..to.seqs];
        if lits.len() + cmds.len() == 0 {
            return;
        }
        if self.learnt.is_some() && cmds.len() < SMALL {
            // SAFETY: as the caller promises.
            return unsafe { self.write_linked::<V3>(dst, from, to) };
        }
        let gain = self.style.min_gain;
        let quick = self.style.quick;
        let mut flags = 0;
        let mut coded = lits;
        // Data that is compressed already has few matches.
        let few = lits.len() <= (to.raw - from.raw) / 4 * 3;
        let mut random = !(quick && few) && huff::looks_random(lits);
        // What the literals take as they are, by the best code or codes.
        let mut plain = None;
        let mut after = None;
        if let Some(a) = &mut self.after
            && !random
            && lits.len() >= huff::MANY_FROM
        {
            let (many, one) = a.plan(lits);
            // Going from code to code takes the decoder longer.
            if many + many / 64.0 < one {
                after = Some(a);
            }
            plain = Some(many.min(one) as u64);
        }
        // Differences between bytes of text are hardly ever better than the text,
        // and looking takes a while for a short block.
        let short = to.raw - from.raw <= dict::MOST;
        if self.style.delta && !(short && is_text(lits)) {
            let deltas = &self.deltas[from.lits..to.lits];
            random = random && huff::looks_random(deltas);
            if !random
                && huff::estimate(deltas) + (lits.len() / 64) as u64 * 8
                    < plain.unwrap_or_else(|| huff::estimate(lits))
            {
                flags |= FLAG_DELTA;
                coded = deltas;
                after = None;
            }
        }
        let mut lens = &self.lens[from.lens..to.lens];
        let offs = &self.offs[from.offs..to.offs];
        let longs = &self.longs[from.longs..to.longs];
        let small =
            (1..SMALL).contains(&cmds.len()) && !self.codes.iter().any(huff::Encoder::can_repeat);
        if small {
            flags |= FLAG_SMALL;
            if !longs.is_empty() {
                flags |= FLAG_LONGS;
            }
        }
        // SAFETY: as the caller promises.
        unsafe { split_offsets::<V3>(offs, &mut self.off_syms, &mut self.bits) };
        if self.style.high && offs.len() >= 64 {
            let low = huff::estimate(&self.off_syms);
            let bits = |syms: &[u8]| syms.iter().map(|&s| s as u64 >> 3).sum::<u64>();
            debug_assert_eq!(bits(&self.off_syms).div_ceil(8), self.bits.len() as u64);
            split_offsets_high(offs, &mut self.high_syms, &mut self.high_bits);
            if huff::estimate(&self.high_syms) < low {
                flags |= FLAG_HIGH;
                std::mem::swap(&mut self.off_syms, &mut self.high_syms);
                std::mem::swap(&mut self.bits, &mut self.high_bits);
            }
        }
        // The bytes of literal lengths, if they are on their own.
        let mut runs = None;
        if self.style.split && !small && lens.len() >= SPLIT_FROM {
            flags |= FLAG_SPLIT;
            // They are written once, so they can be moved.
            let (r, l) =
                split_lengths(cmds, &mut self.lens[from.lens..to.lens + 1], &mut self.runs);
            runs = Some(&self.runs[..r]);
            lens = &self.lens[from.lens..from.lens + l];
        }
        let mut out = Out {
            dst,
            end: self.end,
            full: false,
            gain,
            quick,
        };
        out.bytes(&[flags]);
        out.numbers([lits.len(), cmds.len()]);
        let [lit_code, cmd_code, len_code, off_code, run_code] = &mut self.codes;
        if small {
            let at = out.dst.len();
            out.bytes(&[0]);
            let mut modes = 0;
            // SAFETY: as the caller promises.
            unsafe {
                let sections = [
                    (lit_code, coded),
                    (cmd_code, cmds),
                    (len_code, lens),
                    (off_code, &self.off_syms),
                ];
                for (i, (code, syms)) in sections.into_iter().enumerate() {
                    let mode = out.body::<V3>(code, syms);
                    debug_assert!(mode != huff::MODE_REPEAT);
                    modes |= mode.min(3) << (2 * i);
                }
            }
            out.bytes(&self.bits);
            if !longs.is_empty() {
                out.numbers([longs.len()]);
                out.bytes(longs);
            }
            if !out.full {
                out.dst[at] = modes;
            }
            self.full = out.full;
            return;
        }
        if random {
            out.bytes(&[huff::MODE_RAW]);
            out.bytes(coded);
        } else if let Some(after) = after {
            // SAFETY: as the caller promises.
            unsafe { out.section_after::<V3>(after, coded) };
        } else {
            // SAFETY: as the caller promises.
            unsafe { out.section::<V3>(lit_code, coded) };
        }
        if !cmds.is_empty() {
            let n_runs = runs.map_or(0, |r| r.len());
            out.numbers([offs.len(), n_runs + lens.len(), longs.len()]);
            if runs.is_some() {
                out.numbers([n_runs]);
            }
            // SAFETY: as the caller promises.
            unsafe {
                out.section::<V3>(cmd_code, cmds);
                if let Some(runs) = runs {
                    out.section::<V3>(run_code, runs);
                }
                out.section::<V3>(len_code, lens);
                out.section::<V3>(off_code, &self.off_syms);
            }
            out.numbers([self.bits.len()]);
            out.bytes(&self.bits);
            out.bytes(longs);
        }
        self.full = out.full;
    }
}

impl Chunks {
    /// Writes a chunk with few sequences of a block that follows others; see
    /// `linked`.
    ///
    /// # Safety
    /// With `V3`, the CPU must have AVX2.
    #[inline(always)]
    unsafe fn write_linked<const V3: bool>(&mut self, dst: &mut Vec<u8>, from: Mark, to: Mark) {
        let start = dst.len();
        let learnt = self.learnt.as_mut().unwrap();
        let lits = &self.lits[from.lits..to.lits];
        let cmds = &self.cmds[from.seqs..to.seqs];
        let offs = &self.offs[from.offs..to.offs];
        let longs = &self.longs[from.longs..to.longs];
        let more = self.from + to.raw < self.len;
        let mut head = FLAG_SMALL;
        dst.push(0);
        if more {
            head |= FLAG_MORE;
            dst.extend_from_slice(&[0; 3]);
        }
        varint::put(dst, cmds.len() as u64);
        if !cmds.is_empty() {
            // The length bytes are written once, so they can be moved.
            let (r, l) =
                split_lengths(cmds, &mut self.lens[from.lens..to.lens + 1], &mut self.runs);
            let (runs, lens) = (&self.runs[..r], &self.lens[from.lens..from.lens + l]);
            self.off_syms.clear();
            self.off_syms
                .extend(offs.iter().map(|&off| split_offset(off).0));
            let all = [
                (learnt::COMMANDS, cmds),
                (learnt::RUNS, runs),
                (learnt::LENGTHS, lens),
                (learnt::OFFSETS, &self.off_syms),
            ];
            if cmds.len() < TWO_FROM {
                write_symbols::<1>(dst, learnt, all, offs, 0);
            } else {
                // The length of the first stream takes two bytes.
                let at = dst.len();
                dst.extend_from_slice(&[0; 2]);
                write_symbols::<2>(dst, learnt, all, offs, 0);
                let len = (dst.len() - at - 2) as u16;
                dst[at..at + 2].copy_from_slice(&len.to_le_bytes());
                write_symbols::<2>(dst, learnt, all, offs, 1);
            }
            for (kind, syms) in all {
                learnt.add(kind, syms);
            }
        }
        if !longs.is_empty() {
            head |= FLAG_LONGS;
            varint::put(dst, longs.len() as u64);
            dst.extend_from_slice(longs);
        }
        if head & (FLAG_MORE | FLAG_LONGS) != 0 {
            varint::put(dst, lits.len() as u64);
        }
        let gain = if self.style.quick { 32 } else { 0 };
        let mut codes = Some(learnt.literals());
        let mut coded = lits;
        if self.style.delta && lits.len() >= 64 && !is_text(lits) {
            let deltas = &self.deltas[from.lits..to.lits];
            // They have to bring a code of their own.
            let more = 8 * (40 + lits.len() as u64 / 64);
            if huff::estimate(deltas) + more < huff::estimate(lits) {
                head |= FLAG_DELTA;
                (coded, codes) = (deltas, None);
            }
        }
        // SAFETY: as the caller promises.
        let mode = unsafe { self.codes[0].encode_open::<V3>(dst, coded, codes, gain) };
        if head & FLAG_DELTA == 0 && mode != huff::MODE_RLE {
            learnt.add_literals(lits);
        }
        dst[start] = head | mode << MODE_AT;
        if more {
            let len = (dst.len() - start - 4) as u32;
            dst[start + 1..start + 4].copy_from_slice(&len.to_le_bytes()[..3]);
        }
        self.full = dst.len() >= self.end;
    }
}

impl Encoder {
    /// Gets ready for blocks that follow each other, the first of which comes
    /// after the dictionary, or starts over with those.
    pub(crate) fn link(&mut self, log: u32) {
        match &mut self.chunks.learnt {
            Some(l) => l.reset(),
            l => *l = Some(Box::new(learnt::Encoder::new())),
        }
        if self.chunks.runs.is_empty() {
            self.chunks.runs = vec![0; self.chunks.max_seqs + 1].into();
        }
        self.parser.link(log);
    }

    /// The last block that was encoded counts: the next one may build on it.
    pub(crate) fn commit(&mut self) {
        if let Some(l) = &mut self.chunks.learnt {
            l.commit();
        }
    }

    /// What was at `by` in the text before is at its start now.
    pub(crate) fn slide(&mut self, by: usize) {
        self.parser.slide(by);
    }
}

/// Whether all bytes are ASCII, and none is one that text does not have.
#[inline(always)]
fn is_text(s: &[u8]) -> bool {
    // In parts, for the compiler to make vectors of this and to stop early.
    s.chunks(256).all(|part| {
        part.iter()
            .fold(true, |all, b| all & (b'\t'..0x80).contains(b))
    })
}

/// Where a chunk is written to. Nothing more is once that is `full`.
struct Out<'a> {
    dst: &'a mut Vec<u8>,
    /// What the length of the output must stay below.
    end: usize,
    full: bool,
    /// See [`Style`].
    gain: u32,
    quick: bool,
}

impl Out<'_> {
    fn bytes(&mut self, b: &[u8]) {
        self.full |= self.dst.len() + b.len() >= self.end;
        if !self.full {
            self.dst.extend_from_slice(b);
        }
    }

    fn numbers<const N: usize>(&mut self, numbers: [usize; N]) {
        let mut b = [0; 32];
        let mut at = 0;
        for n in numbers {
            at = varint::set(&mut b, at, n as u64);
        }
        self.bytes(&b[..at]);
    }

    /// # Safety
    /// With `V3`, the CPU must have AVX2.
    #[inline(always)]
    unsafe fn section<const V3: bool>(&mut self, code: &mut huff::Encoder, syms: &[u8]) {
        let at = self.dst.len();
        self.bytes(&[0]);
        // SAFETY: as the caller promises.
        let mode = unsafe { self.body::<V3>(code, syms) };
        if !self.full {
            self.dst[at] = mode;
        }
    }

    /// The same with codes by the symbol before.
    ///
    /// # Safety
    /// With `V3`, the CPU must have AVX2.
    #[inline(always)]
    unsafe fn section_after<const V3: bool>(&mut self, code: &mut huff::AfterEncoder, syms: &[u8]) {
        let at = self.dst.len();
        self.bytes(&[0]);
        if self.full {
            return;
        }
        self.make_room(huff::section_room_after(syms.len()));
        // SAFETY: as the caller promises.
        match unsafe { code.encode_body::<V3>(self.dst, syms, self.end) } {
            Some(mode) => self.dst[at] = mode,
            None => self.full = true,
        }
    }

    /// Writing is faster with more room than what is written takes, but the block
    /// may never have more than it is allowed to take.
    fn make_room(&mut self, n: usize) {
        let most = self.end.saturating_sub(self.dst.len());
        self.dst.reserve(n.min(most));
    }

    /// Writes a section without its mode, which is returned.
    ///
    /// # Safety
    /// With `V3`, the CPU must have AVX2.
    #[inline(always)]
    unsafe fn body<const V3: bool>(&mut self, code: &mut huff::Encoder, syms: &[u8]) -> u8 {
        if self.full {
            return 0;
        }
        self.make_room(huff::section_room(syms.len()));
        // SAFETY: as the caller promises.
        let mode =
            unsafe { code.encode_body::<V3>(self.dst, syms, self.gain, self.quick, self.end) };
        self.full = mode.is_none();
        mode.unwrap_or(0)
    }
}

/// A place in a chunk: how many it has of everything up to there.
#[derive(Clone, Copy, Default)]
struct Mark {
    lits: usize,
    seqs: usize,
    lens: usize,
    offs: usize,
    longs: usize,
    /// Bytes of input.
    raw: usize,
}

impl Mark {
    /// Whether the decoder has room for a chunk that starts at `from` and ends
    /// here, in a block that goes on up to `len`.
    fn fits(&self, from: &Mark, len: usize) -> bool {
        let taken = |m: &Mark| m.lits + m.seqs + m.lens + m.offs;
        let n = taken(self) - taken(from);
        // Literals on their own are decoded in place.
        n <= KEPT || self.seqs == from.seqs || n + ROOM <= len - self.raw
    }
}

/// Splits offsets into symbols and extra bits; see `lz`. With `V3`, for CPUs
/// with AVX2.
///
/// # Safety
/// The CPU must have what `V3` says.
#[inline(always)]
pub(crate) unsafe fn split_offsets<const V3: bool>(
    offs: &[u32],
    syms: &mut Vec<u8>,
    bits: &mut Vec<u8>,
) {
    let n = offs.len();
    syms.clear();
    syms.reserve(n);
    bits.clear();
    bits.reserve(n * 3 + 16);
    // SAFETY: room for all symbols was just reserved. An offset has at most
    // 23 extra bits, so the bits take under 3 bytes each and every 8-byte
    // store fits. Both lengths cover only written bytes. Two offsets have at
    // most 46 bits, which is few enough for `push`.
    unsafe {
        let mut to = syms.as_mut_ptr();
        let mut w = LowBits {
            p: bits.as_mut_ptr(),
            acc: 0,
            n: 0,
        };
        #[cfg(target_arch = "x86_64")]
        let offs = if V3 {
            let (eights, rest) = offs.as_chunks::<8>();
            for eight in eights {
                let (x, k) = split_eight(eight, to);
                to = to.add(8);
                for (x, k) in x.into_iter().zip(k) {
                    w.push(x, k as u32);
                }
            }
            rest
        } else {
            offs
        };
        let (twos, last) = offs.as_chunks::<2>();
        for &[a, b] in twos {
            let ((a, xa, ka), (b, xb, kb)) = (split_offset(a), split_offset(b));
            to.cast::<[u8; 2]>().write([a, b]);
            to = to.add(2);
            w.push(xa as u64 | (xb as u64) << ka, ka + kb);
        }
        if let &[a] = last {
            let (a, x, k) = split_offset(a);
            to.write(a);
            w.push(x as u64, k);
        }
        syms.set_len(n);
        let len = w.p.offset_from(bits.as_ptr()) as usize + (w.n > 0) as usize;
        bits.set_len(len);
    }
}

/// The same as [`FLAG_HIGH`] says.
fn split_offsets_high(offs: &[u32], syms: &mut Vec<u8>, bits: &mut Vec<u8>) {
    syms.clear();
    bits.clear();
    let (mut acc, mut n) = (0u64, 0);
    for &off in offs {
        let (sym, x, k) = split_offset_high(off);
        syms.push(sym);
        acc |= (x as u64) << n;
        n += k;
        while n >= 8 {
            bits.push(acc as u8);
            acc >>= 8;
            n -= 8;
        }
    }
    if n > 0 {
        bits.push(acc as u8);
    }
}

/// Takes the bytes of literal counts out of the length bytes of `cmds` and puts
/// them in `runs`; those of matches close ranks. Returns how many there are of
/// each. Both need room for one byte more.
#[inline(always)]
fn split_lengths(cmds: &[u8], lens: &mut [u8], runs: &mut [u8]) -> (usize, usize) {
    let (mut i, mut r, mut l) = (0, 0, 0);
    for &c in cmds {
        // Moved always and kept only if they are there.
        runs[r] = lens[i];
        let more = (c as u32 & LL_MORE == LL_MORE) as usize;
        (i, r) = (i + more, r + more);
        lens[l] = lens[i];
        let more = (c as u32 >> 2 & ML_MORE == ML_MORE) as usize;
        (i, l) = (i + more, l + more);
    }
    (r, l)
}

/// Splits eight offsets. The symbols go to `to`. Returns the extra bits of
/// each two together, and how many those are.
///
/// # Safety
/// The CPU must have AVX2, and `to` must have room for 8 bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn split_eight(offs: &[u32; 8], to: *mut u8) -> ([u64; 4], [u64; 4]) {
    use std::arch::x86_64::*;
    let all = |x| _mm256_set1_epi32(x);
    // SAFETY: `offs` is as long as a vector.
    let v = _mm256_add_epi32(unsafe { _mm256_loadu_si256(offs.as_ptr().cast()) }, all(7));
    // A float's exponent tells where the top bit is. Without the bit after
    // it, rounding cannot make it another.
    let top = _mm256_andnot_si256(_mm256_srli_epi32::<1>(v), v);
    let top = _mm256_srli_epi32::<23>(_mm256_castps_si256(_mm256_cvtepi32_ps(top)));
    let n = _mm256_sub_epi32(top, all(127 + 3));
    let sym = _mm256_or_si256(_mm256_slli_epi32::<3>(n), _mm256_and_si256(v, all(7)));
    // The low bytes of all, side by side.
    let sym = _mm256_shuffle_epi8(sym, all(0x0c08_0400));
    let (low, high) = (
        _mm256_castsi256_si128(sym),
        _mm256_extracti128_si256::<1>(sym),
    );
    // SAFETY: the caller has room for these 8 bytes.
    unsafe { _mm_storel_epi64(to.cast(), _mm_unpacklo_epi32(low, high)) };
    let x = _mm256_xor_si256(_mm256_srli_epi32::<3>(v), _mm256_sllv_epi32(all(1), n));
    // The second of each two goes above the first.
    let none = _mm256_setzero_si256();
    let (n0, n1) = (
        _mm256_blend_epi32::<0xaa>(n, none),
        _mm256_srli_epi64::<32>(n),
    );
    let (x0, x1) = (
        _mm256_blend_epi32::<0xaa>(x, none),
        _mm256_srli_epi64::<32>(x),
    );
    let x = _mm256_or_si256(x0, _mm256_sllv_epi64(x1, n0));
    let n = _mm256_add_epi64(n0, n1);
    // SAFETY: any bytes are fine for both types, which have the same size.
    unsafe {
        (
            std::mem::transmute::<__m256i, [u64; 4]>(x),
            std::mem::transmute::<__m256i, [u64; 4]>(n),
        )
    }
}

/// A bit stream being written, first bits lowest.
struct LowBits {
    p: *mut u8,
    /// The `n` bits that are not written yet, fewer than 8.
    acc: u64,
    n: u32,
}

impl LowBits {
    /// Adds the `k` bits of `x`, at most 56.
    ///
    /// # Safety
    /// Eight bytes must be writable at `p`.
    #[inline(always)]
    unsafe fn push(&mut self, x: u64, k: u32) {
        debug_assert!(k <= 56 && x >> k == 0);
        let (acc, n) = (self.acc | x << self.n, self.n + k);
        // SAFETY: the caller vouches for the bytes.
        unsafe {
            self.p.cast::<u64>().write_unaligned(acc.to_le());
            self.p = self.p.add((n >> 3) as usize);
        }
        self.acc = acc >> (n & 56);
        self.n = n & 7;
    }
}

/// Appends stream `k` of `S`, which has every `S`th symbol of each kind, and the
/// offsets' extra bits after their symbols.
#[inline(always)]
fn write_symbols<const S: usize>(
    dst: &mut Vec<u8>,
    learnt: &learnt::Encoder,
    all: [(usize, &[u8]); 4],
    offs: &[u32],
    k: usize,
) {
    // At most 11 bits for a symbol, and 23 more for an offset.
    dst.reserve(all.iter().map(|a| 2 * a.1.len()).sum::<usize>() + 3 * offs.len() + 16);
    let of = |kind: usize| learnt.code(kind);
    // SAFETY: that is room for all of them and a word more. A word is flushed in
    // time: at most 44 or 34 bits are added to 7.
    unsafe {
        let mut w = HighBits {
            p: dst.as_mut_ptr().add(dst.len()),
            acc: 0,
            n: 0,
        };
        for &(kind, syms) in &all[..3] {
            let codes = of(kind);
            for some in syms.chunks(4 * S) {
                for &s in some.iter().skip(k).step_by(S) {
                    w.code(codes[s as usize]);
                }
                w.flush();
            }
        }
        let (kind, syms) = all[3];
        let codes = of(kind);
        for (&s, &off) in syms.iter().zip(offs).skip(k).step_by(S) {
            let (_, x, bits) = split_offset(off);
            w.code(codes[s as usize]);
            w.push(x as u64, bits);
            w.flush();
        }
        let len = w.p.offset_from(dst.as_ptr()) as usize + (w.n > 0) as usize;
        dst.set_len(len);
    }
}

/// A bit stream being written, first bits highest.
struct HighBits {
    p: *mut u8,
    /// The last `n` bits are not written yet.
    acc: u64,
    n: u32,
}

impl HighBits {
    /// Adds the `k` bits of `x`. At most 64 may wait.
    #[inline(always)]
    fn push(&mut self, x: u64, k: u32) {
        debug_assert!(k < 64 && x >> k == 0 && self.n + k <= 64);
        self.acc = self.acc << k | x;
        self.n += k;
    }

    /// Adds a code as `huff` has them: in the top bits, with its length in the
    /// low ones.
    #[inline(always)]
    fn code(&mut self, c: u64) {
        let k = c as u32 & 63;
        self.push(c >> (64 - k), k);
    }

    /// Writes all but at most 7 bits.
    ///
    /// # Safety
    /// Eight bytes must be writable at `p`.
    #[inline(always)]
    unsafe fn flush(&mut self) {
        // In two steps, since there may be none.
        let w = (self.acc << 1) << (63 - self.n);
        // SAFETY: the caller vouches for the bytes.
        unsafe {
            self.p.cast::<[u8; 8]>().write_unaligned(w.to_be_bytes());
            self.p = self.p.add((self.n >> 3) as usize);
        }
        self.n &= 7;
    }
}

/// Where the next parts of a chunk go, for a parser that keeps them in
/// registers.
#[derive(Clone, Copy)]
pub(crate) struct Cursor {
    lits: *mut u8,
    cmds: *mut u8,
    lens: *mut u8,
    offs: *mut u32,
}

/// Where a parser sends its sequences.
pub(crate) struct Sink<'a> {
    c: &'a mut Chunks,
    /// The block, and what it may refer to.
    pub(crate) src: &'a [u8],
    /// The same, with [`parse::ROOM`] bytes more or nothing.
    pub(crate) text: &'a [u8],
    dst: &'a mut Vec<u8>,
}

impl Sink<'_> {
    /// What blocks before this one have taught, if they count.
    pub(crate) fn learnt(&self) -> Option<&learnt::Encoder> {
        self.c.learnt.as_deref()
    }

    /// Input position after the last sequence: where its literals start.
    #[inline(always)]
    pub(crate) fn at(&self) -> usize {
        self.c.at
    }

    /// The recent offsets the next sequence will see.
    #[inline(always)]
    pub(crate) fn reps(&self) -> [u32; 3] {
        self.c.reps
    }

    /// Adds a sequence: literals from the last one's end to `pos`, then a
    /// match of `ml` bytes from `off` back.
    #[inline(always)]
    pub(crate) fn seq(&mut self, pos: usize, ml: usize, off: u32) {
        let ll = pos - self.c.at;
        debug_assert!(ml >= MIN_MATCH && off as usize <= pos && off > 0);
        if ll > self.c.max_lits - self.c.n_lits || self.c.n_seqs == self.c.max_seqs {
            self.make_room(pos);
        }
        let [a, b, d] = self.c.reps;
        let mut kind = 3;
        let mut reps = [off, a, b];
        if off == a {
            kind = 0;
            reps = [a, b, d];
        }
        if off == b || off == d {
            (kind, reps) = if off == b {
                (1, [b, a, d])
            } else {
                (2, [d, a, b])
            };
        }
        self.push(pos, ml, off, kind, reps);
    }

    /// The start of an empty chunk, for `seq_at`.
    pub(crate) fn cursor(&mut self) -> Cursor {
        debug_assert!(self.c.n_seqs + self.c.n_lits == 0);
        Cursor {
            lits: self.c.lits.as_mut_ptr(),
            cmds: self.c.cmds.as_mut_ptr(),
            lens: self.c.lens.as_mut_ptr(),
            offs: self.c.offs.as_mut_ptr(),
        }
    }

    /// Adds a sequence as `seq` does, but checks nothing and leaves the state
    /// of the chunk to the caller: `ll` literals from `from` on, a match of
    /// `ml` bytes from `off` back, and which offset that is.
    ///
    /// # Safety
    /// `w` must stand for all that was added to this chunk. With this sequence
    /// it may have no more than its style allows, `max_lits` and `max_seqs`, and
    /// all but this one must lie within [`CHUNK`] bytes. [`more_at`] tells how
    /// far it can go on. The input must have [`SLACK`] bytes after the literals.
    ///
    /// [`more_at`]: Self::more_at
    #[inline(always)]
    pub(crate) unsafe fn seq_at(
        &mut self,
        mut w: Cursor,
        from: usize,
        ll: usize,
        ml: usize,
        off: u32,
        kind: u32,
    ) -> Cursor {
        debug_assert!(from + ll + SLACK <= self.src.len() && ml >= MIN_MATCH);
        // SAFETY: a vector starts at or before the last literal, so SLACK
        // bytes are enough after both the input's and the chunk's literals.
        // There is room for this command and offset, and for the length bytes
        // of every sequence and one more.
        unsafe {
            let s = self.src.as_ptr().add(from);
            let mut k = 0;
            loop {
                let v = s.add(k).cast::<[u8; SLACK]>().read_unaligned();
                w.lits.add(k).cast::<[u8; SLACK]>().write_unaligned(v);
                k += SLACK;
                if k >= ll {
                    break;
                }
            }
            w.lits = w.lits.add(ll);
            // What a sequence may lack is written always and kept only if it
            // is there, since that is hard to predict.
            *w.offs = off;
            w.offs = w.offs.add((kind == 3) as usize);
            let (ll, ml) = (ll as u32, ml as u32);
            *w.cmds = command(ll, ml, kind);
            w.cmds = w.cmds.add(1);
            for (v, min) in [(ll, LL_MORE), (ml, ML_MORE + MIN_MATCH as u32)] {
                *w.lens = v.wrapping_sub(min) as u8;
                if v >= min + LONG {
                    *w.lens = self.c.long_len(v - min);
                }
                w.lens = w.lens.add((v >= min) as usize);
            }
        }
        w
    }

    /// How many more input bytes the chunk takes for sure, after literals
    /// `from..to`, if each four bytes may be a sequence and all of them
    /// literals. Ends it if those are few, and then starts the next.
    ///
    /// # Safety
    /// As for `seq_at`.
    #[cold]
    pub(crate) unsafe fn more_at(
        &mut self,
        mut w: Cursor,
        from: &mut usize,
        to: usize,
    ) -> (Cursor, usize) {
        let c = &*self.c;
        // SAFETY: both point into the buffers they are compared with.
        let (lits, seqs) = unsafe {
            (
                w.lits.offset_from(c.lits.as_ptr()) as usize + to - *from,
                w.cmds.offset_from(c.cmds.as_ptr()) as usize,
            )
        };
        let more = |lits: usize, seqs: usize, raw: usize| {
            (c.max_lits.saturating_sub(lits))
                .min(4 * (c.max_seqs - seqs))
                .min(CHUNK.saturating_sub(raw))
        };
        let (left, new) = (more(lits, seqs, to - c.from), more(0, 0, 0));
        if left >= CHUNK / 16 {
            return (w, left);
        }
        // SAFETY: as the caller promises.
        w = unsafe { self.end_at(w, *from, to) };
        *from = to;
        (w, new)
    }

    /// Ends the chunk after literals `from..to`, and starts the next.
    ///
    /// # Safety
    /// As for `seq_at`.
    unsafe fn end_at(&mut self, w: Cursor, from: usize, to: usize) -> Cursor {
        // SAFETY: as the caller promises.
        unsafe { self.leave(w, from, [0; 2]) };
        self.literals(to - from);
        self.c.write(self.dst);
        self.cursor()
    }

    /// Goes back to `seq`, after a match that ended at `at`. `reps` are the
    /// last two offsets.
    ///
    /// # Safety
    /// As for `seq_at`.
    pub(crate) unsafe fn leave(&mut self, w: Cursor, at: usize, reps: [u32; 2]) {
        let c = &mut *self.c;
        // SAFETY: all of these point into the buffers they came from.
        unsafe {
            c.n_lits = w.lits.offset_from(c.lits.as_ptr()) as usize;
            c.n_seqs = w.cmds.offset_from(c.cmds.as_ptr()) as usize;
            c.n_lens = w.lens.offset_from(c.lens.as_ptr()) as usize;
            c.n_offs = w.offs.offset_from(c.offs.as_ptr()) as usize;
        }
        debug_assert!(c.n_lits <= c.max_lits && c.n_seqs <= c.max_seqs);
        c.at = at;
        // The third was not kept track of. No offset is 0, so it is not used.
        c.reps = [reps[0], reps[1], 0];
    }

    /// Adds a sequence that uses the second most recent offset.
    #[inline(always)]
    pub(crate) fn seq_second(&mut self, pos: usize, ml: usize) {
        let ll = pos - self.c.at;
        if ll > self.c.max_lits - self.c.n_lits || self.c.n_seqs == self.c.max_seqs {
            self.make_room(pos);
        }
        let [a, b, d] = self.c.reps;
        self.push(pos, ml, b, 1, [b, a, d]);
    }

    #[inline(always)]
    fn push(&mut self, pos: usize, ml: usize, off: u32, kind: u32, reps: [u32; 3]) {
        let ll = (pos - self.c.at) as u32;
        self.literals(ll as usize);
        let c = &mut *self.c;
        if c.style.high && pos < off as usize + dict::LEN {
            c.borrowed += ml;
        }
        c.reps = reps;
        // Written always and kept only if new, to avoid a branch.
        c.offs[c.n_offs] = off;
        c.n_offs += (kind == 3) as usize;
        c.cmds[c.n_seqs] = command(ll, ml as u32, kind);
        c.n_seqs += 1;
        c.push_len(ll, LL_MORE);
        c.push_len(ml as u32, ML_MORE + MIN_MATCH as u32);
        c.at = pos + ml;
        if c.at - c.from >= CHUNK {
            self.c.write(self.dst);
        }
    }

    /// Adds the next `n` input bytes to the chunk's literals.
    #[inline(always)]
    fn literals(&mut self, n: usize) {
        let c = &mut *self.c;
        let from = c.at;
        let to = c.n_lits;
        let off = c.reps[0] as usize;
        // Whole vectors while the input has them; the excess is overwritten.
        let wild = from + n + SLACK <= self.src.len() && to + n <= c.max_lits;
        if wild && !c.style.delta {
            // SAFETY: the last vector starts under `n`, so it ends within
            // SLACK bytes after the `n` that were just checked against the
            // input. `lits` has as many past `max_lits`.
            unsafe {
                let s = self.src.as_ptr().add(from);
                let d = c.lits.as_mut_ptr().add(to);
                let mut k = 0;
                loop {
                    let v = s.add(k).cast::<[u8; SLACK]>().read_unaligned();
                    d.add(k).cast::<[u8; SLACK]>().write_unaligned(v);
                    k += SLACK;
                    if k >= n {
                        break;
                    }
                }
            }
        } else if wild && off <= from {
            // SAFETY: as above, also for `deltas`, which is as long as `lits`
            // when the style has them. `base` starts in the input too.
            unsafe {
                let s = self.src.as_ptr().add(from);
                let base = s.sub(off);
                let d = c.lits.as_mut_ptr().add(to);
                let e = c.deltas.as_mut_ptr().add(to);
                let mut k = 0;
                loop {
                    let v = s.add(k).cast::<[u8; SLACK]>().read_unaligned();
                    let b = base.add(k).cast::<[u8; SLACK]>().read_unaligned();
                    d.add(k).cast::<[u8; SLACK]>().write_unaligned(v);
                    let mut x = [0; SLACK];
                    for i in 0..SLACK {
                        x[i] = v[i].wrapping_sub(b[i]);
                    }
                    e.add(k).cast::<[u8; SLACK]>().write_unaligned(x);
                    k += SLACK;
                    if k >= n {
                        break;
                    }
                }
            }
        } else {
            let s = &self.src[from..from + n];
            c.lits[to..to + n].copy_from_slice(s);
            if c.style.delta {
                let d = &mut c.deltas[to..to + n];
                let skip = off.saturating_sub(from).min(n);
                d[..skip].copy_from_slice(&s[..skip]);
                let base = &self.src[from.saturating_sub(off)..];
                for ((d, s), b) in d[skip..].iter_mut().zip(&s[skip..]).zip(base) {
                    *d = s.wrapping_sub(*b);
                }
            }
        }
        c.n_lits += n;
        c.at += n;
    }

    /// Ends chunks until the literals up to `pos` fit in one.
    #[cold]
    fn make_room(&mut self, pos: usize) {
        self.c.write(self.dst);
        while pos - self.c.at > self.c.max_lits {
            self.literals(self.c.max_lits);
            self.c.write(self.dst);
        }
    }

    /// Adds the input up to `end` as literals and ends the chunk.
    pub(crate) fn end_chunk(&mut self, end: usize) {
        if end - self.c.at > self.c.max_lits - self.c.n_lits {
            self.make_room(end);
        }
        self.literals(end - self.c.at);
        self.c.write(self.dst);
    }

    /// Adds the rest of the input as literals and ends the last chunk.
    fn finish(mut self) {
        self.end_chunk(self.src.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    /// Offsets of every size and in every number, against the plain meaning
    /// of the format.
    #[test]
    fn offsets_split() {
        let mut r = Rng::new(8);
        let (mut syms, mut bits) = (Vec::new(), Vec::new());
        let edges = (0..=26).flat_map(|k| (1u32 << k).saturating_sub(9).max(1)..=1 << k);
        let edges: Vec<u32> = edges.collect();
        for case in 0..3000 {
            let offs: Vec<u32> = (0..case % 70)
                .map(|_| match case % 3 {
                    0 => edges[r.below(edges.len() as u32) as usize],
                    1 => 1 << 26,
                    _ => 1 + (r.below(1 << 26) >> r.below(26)),
                })
                .collect();
            let (mut want, mut all) = (Vec::new(), Vec::new());
            for &off in &offs {
                let (sym, x, k) = split_offset(off);
                want.push(sym);
                all.extend((0..k).map(|b| x >> b & 1));
            }
            let packed: Vec<u8> = all
                .chunks(8)
                .map(|c| c.iter().rev().fold(0, |b, &x| b << 1 | x as u8))
                .collect();
            let mut check = |v3: bool| {
                // SAFETY: `v3` is true only if the CPU has AVX2.
                unsafe {
                    match v3 {
                        true => split_offsets::<true>(&offs, &mut syms, &mut bits),
                        false => split_offsets::<false>(&offs, &mut syms, &mut bits),
                    }
                }
                assert_eq!((&syms, &bits), (&want, &packed), "{offs:?}, {v3}");
            };
            check(false);
            check(crate::cpu::fast_x86());
        }
    }
}
