//! Encoder for the LZ engine: gathers sequences and writes chunks. The match
//! finders that feed it are in `parse`; see `lz` for the format.

use crate::huff;
use crate::lz::*;
use crate::parse::{self, Parser};
use crate::varint;

/// Compresses blocks. Keep one per thread to reuse its tables.
pub(crate) struct Encoder {
    parser: Parser,
    chunks: Chunks,
    fast_x86: bool,
}

impl Encoder {
    /// An encoder for a level from 1 to [`parse::MAX_LEVEL`]; others are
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
        self
    }

    /// Appends the coded block for `src` to `dst`. Returns false, leaving
    /// `dst` as it was, if the block does not shrink.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.encode_x86(dst, src) },
            _ => self.encode_any(dst, src),
        }
    }

    /// [`encode_any`](Self::encode_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn encode_x86(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        self.encode_any(dst, src)
    }

    #[inline(always)]
    fn encode_any(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        let start = dst.len();
        self.chunks.begin();
        let mut out = Sink {
            c: &mut self.chunks,
            src,
            dst,
        };
        self.parser.run(&mut out);
        out.finish();
        if dst.len() - start >= src.len() {
            dst.truncate(start);
            return false;
        }
        true
    }
}

/// How a level writes its chunks.
#[derive(Clone, Copy)]
pub(crate) struct Style {
    /// Raw bytes after which a chunk ends.
    pub(crate) chunk: usize,
    /// Sections are coded only if that saves over `len >> min_gain` bytes.
    pub(crate) min_gain: u32,
    /// Try delta literals.
    pub(crate) delta: bool,
    /// Code nothing: every section is raw, and all offsets fit 16 bits.
    pub(crate) raw: bool,
}

/// The chunk being gathered. Its buffers never grow.
pub(crate) struct Chunks {
    style: Style,
    codes: [huff::Encoder; 4],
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
    reps: [u32; 3],
    /// Input position after the last sequence, and where the chunk began.
    at: usize,
    from: usize,
    fast_x86: bool,
}

const SLACK: usize = 32;

impl Chunks {
    fn new(style: Style) -> Self {
        Chunks {
            style,
            codes: Default::default(),
            lits: vec![0; MAX_LITS + SLACK].into(),
            n_lits: 0,
            deltas: vec![0; if style.delta { MAX_LITS + SLACK } else { 0 }].into(),
            cmds: vec![0; MAX_SEQS].into(),
            n_seqs: 0,
            lens: vec![0; 2 * MAX_SEQS + 1].into(),
            n_lens: 0,
            offs: vec![0; MAX_SEQS].into(),
            n_offs: 0,
            // A long length needs 224 raw bytes, except in the last sequence
            // of a chunk, so few can be in one.
            longs: Vec::with_capacity(8 * (CHUNK / LONG as usize + 2)),
            off_syms: Vec::with_capacity(MAX_SEQS),
            bits: Vec::with_capacity(3 * MAX_SEQS + 16),
            reps: FIRST_REPS,
            at: 0,
            from: 0,
            fast_x86: crate::cpu::fast_x86(),
        }
    }

    fn begin(&mut self) {
        for c in &mut self.codes {
            c.reset();
        }
        self.clear();
        self.reps = FIRST_REPS;
        self.at = 0;
        self.from = 0;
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
            self.long_len(x);
        }
    }

    #[cold]
    fn long_len(&mut self, x: u32) {
        let (b, more, n) = split_long(x);
        self.lens[self.n_lens - 1] = b;
        self.longs.extend_from_slice(&more[..n]);
    }

    #[inline(never)]
    fn write(&mut self, dst: &mut Vec<u8>) {
        match self.fast_x86 {
            // SAFETY: `fast_x86` is set only on CPUs with these features.
            #[cfg(target_arch = "x86_64")]
            true => unsafe { self.write_x86(dst) },
            _ => self.write_any(dst),
        }
    }

    /// [`write_any`](Self::write_any) compiled for x86-64-v3.
    ///
    /// # Safety
    /// The CPU must have AVX2, BMI1, BMI2 and LZCNT.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn write_x86(&mut self, dst: &mut Vec<u8>) {
        self.write_any(dst)
    }

    #[inline(always)]
    fn write_any(&mut self, dst: &mut Vec<u8>) {
        if self.n_lits + self.n_seqs == 0 {
            return;
        }
        if self.style.raw {
            return self.write_raw(dst);
        }
        let lits = &self.lits[..self.n_lits];
        let gain = self.style.min_gain;
        let mut flags = 0;
        let mut coded = lits;
        let mut random = huff::looks_random(lits);
        if self.style.delta {
            let deltas = &self.deltas[..self.n_lits];
            random = random && huff::looks_random(deltas);
            if !random
                && huff::estimate(deltas) + (self.n_lits / 64) as u64 * 8 < huff::estimate(lits)
            {
                flags |= FLAG_DELTA;
                coded = deltas;
            }
        }
        dst.push(flags);
        varint::put(dst, self.n_lits as u64);
        varint::put(dst, self.n_seqs as u64);
        let [lit_code, cmd_code, len_code, off_code] = &mut self.codes;
        if random {
            huff::raw(dst, coded);
        } else {
            lit_code.encode(dst, coded, gain);
        }
        if self.n_seqs == 0 {
            self.clear();
            return;
        }
        varint::put(dst, self.n_offs as u64);
        varint::put(dst, self.n_lens as u64);
        varint::put(dst, self.longs.len() as u64);
        cmd_code.encode(dst, &self.cmds[..self.n_seqs], gain);
        len_code.encode(dst, &self.lens[..self.n_lens], gain);
        split_offsets(
            &self.offs[..self.n_offs],
            &mut self.off_syms,
            &mut self.bits,
        );
        off_code.encode(dst, &self.off_syms, gain);
        varint::put(dst, self.bits.len() as u64);
        dst.extend_from_slice(&self.bits);
        dst.extend_from_slice(&self.longs);
        self.clear();
    }

    /// Writes the chunk with nothing coded.
    #[inline(always)]
    fn write_raw(&mut self, dst: &mut Vec<u8>) {
        dst.push(FLAG_NEAR);
        varint::put(dst, self.n_lits as u64);
        varint::put(dst, self.n_seqs as u64);
        huff::raw(dst, &self.lits[..self.n_lits]);
        if self.n_seqs > 0 {
            varint::put(dst, self.n_offs as u64);
            varint::put(dst, self.n_lens as u64);
            varint::put(dst, self.longs.len() as u64);
            huff::raw(dst, &self.cmds[..self.n_seqs]);
            huff::raw(dst, &self.lens[..self.n_lens]);
            let offs = &self.offs[..self.n_offs];
            let at = dst.len();
            dst.resize(at + 2 * offs.len(), 0);
            for (d, &o) in dst[at..].as_chunks_mut::<2>().0.iter_mut().zip(offs) {
                *d = (o as u16).to_le_bytes();
            }
            dst.extend_from_slice(&self.longs);
        }
        self.clear();
    }
}

/// Splits offsets into symbols and extra bits; see `lz`.
#[inline(always)]
fn split_offsets(offs: &[u32], syms: &mut Vec<u8>, bits: &mut Vec<u8>) {
    syms.clear();
    syms.reserve(offs.len());
    bits.clear();
    bits.reserve(offs.len() * 3 + 16);
    // SAFETY: room for all symbols was just reserved. An offset has at most
    // 23 extra bits, so the bits take under 3 bytes each and every 8-byte
    // store fits. Both lengths cover only written bytes.
    unsafe {
        let mut p = bits.as_mut_ptr();
        let (mut acc, mut n) = (0u64, 0u32);
        for (i, &o) in offs.iter().enumerate() {
            let (s, x, k) = split_offset(o);
            syms.as_mut_ptr().add(i).write(s);
            acc |= (x as u64) << n;
            n += k;
            p.cast::<u64>().write_unaligned(acc.to_le());
            p = p.add((n >> 3) as usize);
            acc >>= n & 56;
            n &= 7;
        }
        syms.set_len(offs.len());
        let len = p.offset_from(bits.as_ptr()) as usize + (n > 0) as usize;
        bits.set_len(len);
    }
}

/// Where a parser sends its sequences.
pub(crate) struct Sink<'a> {
    c: &'a mut Chunks,
    pub(crate) src: &'a [u8],
    dst: &'a mut Vec<u8>,
}

impl Sink<'_> {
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
        if ll > MAX_LITS - self.c.n_lits || self.c.n_seqs == MAX_SEQS {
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

    /// Adds a sequence that uses the second most recent offset.
    #[inline(always)]
    pub(crate) fn seq_second(&mut self, pos: usize, ml: usize) {
        if pos - self.c.at > MAX_LITS - self.c.n_lits || self.c.n_seqs == MAX_SEQS {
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
        c.reps = reps;
        // Written always and kept only if new, to avoid a branch.
        c.offs[c.n_offs] = off;
        c.n_offs += (kind == 3) as usize;
        c.cmds[c.n_seqs] = command(ll, ml as u32, kind);
        c.n_seqs += 1;
        c.push_len(ll, LL_MORE);
        c.push_len(ml as u32, ML_MORE + MIN_MATCH as u32);
        c.at = pos + ml;
        if c.at - c.from >= c.style.chunk {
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
        let wild = from + n + SLACK <= self.src.len() && to + n <= MAX_LITS;
        if wild && !c.style.delta {
            // SAFETY: the last vector starts under `n`, so it ends within
            // SLACK bytes after the `n` that were just checked against the
            // input. `lits` has as many past MAX_LITS.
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
        while pos - self.c.at > MAX_LITS {
            self.literals(MAX_LITS);
            self.c.write(self.dst);
        }
    }

    /// Adds the input up to `end` as literals and ends the chunk.
    pub(crate) fn end_chunk(&mut self, end: usize) {
        if end - self.c.at > MAX_LITS - self.c.n_lits {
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
