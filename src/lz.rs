//! The format shared by the encoders (`near` for level 1, `lzenc` for the
//! others) and the decoder (`lzdec`) of pressa's LZ engine, levels 1 to 8.
//!
//! A block is a list of chunks of about 256 KiB. Matches may reach back to the
//! start of the block. A chunk is a list of sequences: copy `ll` literals,
//! then `ml` bytes from `off` bytes back. After its last sequence, the chunk's
//! remaining literals are copied.
//!
//! ```text
//! u8      flags: bit 0 literals are deltas; bit 1 is for level 1, whose
//!         chunks are laid out in another way (see `near`); for the others
//!         see below
//! varint  literals, varint sequences
//! section literals                                (see `huff`)
//! if sequences > 0:
//!   varint  new offsets, varint lengths, varint long length bytes
//!   section commands, one byte a sequence
//!   section lengths, one byte each
//!   offsets: a section of symbols, varint n, n bytes of extra bits
//!   the long length bytes
//! ```
//!
//! With flag bit 2 a chunk has fewer than 1024 sequences, and at least one, and
//! says less. A byte with the modes of its sections comes after the number of
//! sequences: two bits each for literals, commands, lengths and offset symbols,
//! lowest first. They are what the modes are otherwise, except that 3 stands for
//! the fixed code. Sections start without theirs. There is no number of new
//! offsets, lengths and bytes of extra bits, which follow from the commands and
//! the symbols. And there are long length bytes only with flag bit 3, and then
//! a varint with their number.
//!
//! With flag bit 4 the numbers go on with a varint r. Then the lengths of literals
//! are in a section of their own, which has r bytes and comes before that of the
//! others.
//!
//! A command packs three fields: bits 0-1 the literal count (3 means 3 plus a
//! length byte), bits 2-5 the match length less 3 (15 means 18 plus a length
//! byte), bits 6-7 which offset: 0 to 2 name the last, second and third most
//! recent, 3 takes the next new offset. The offset used moves to the front of
//! the recent list, which starts as 1, 4, 8 in each block.
//!
//! Length bytes below 224 are the value. Larger ones take more bytes from the
//! long length bytes: see [`long_length`].
//!
//! An offset is sent as `v = off + 7`: a symbol holding the position of the
//! top bit of `v` and its low three bits, and the bits between as extra bits.
//! Keeping the low bits in the symbol catches the alignment of tables and
//! machine code. In text they mean nothing. There, with flag bit 5, the symbol has
//! the three bits below the top one instead, and the rest are the extra bits.
//!
//! Delta literals are sent as their difference from the byte at the most
//! recent offset, or from 0 where that is before the block.

pub(crate) const MIN_MATCH: usize = 3;
/// Raw bytes after which the encoder ends a chunk.
pub(crate) const CHUNK: usize = 1 << (18 - SMALLER);
/// Fuzzers try small inputs, which would never fill a chunk. So for them the
/// encoders cut 64 times as often.
pub(crate) const SMALLER: u32 = if cfg!(fuzzing) { 6 } else { 0 };
/// Limits on what a chunk may hold.
pub(crate) const MAX_LITS: usize = 1 << 18;
pub(crate) const MAX_SEQS: usize = 1 << 16;

/// What a decoder keeps to unpack sections in. Those of a chunk that are not
/// raw may hold more symbols than this only if the block goes on behind the
/// chunk for as many bytes and [`ROOM`] more. Then they fit in the output that
/// is still to be written.
pub(crate) const KEPT: usize = 1 << 15;
pub(crate) const ROOM: usize = 64;

pub(crate) const FLAG_DELTA: u8 = 1;
pub(crate) const FLAG_NEAR: u8 = 2;
pub(crate) const FLAG_SMALL: u8 = 4;
pub(crate) const FLAG_LONGS: u8 = 8;
/// The length bytes of literals have a section of their own.
pub(crate) const FLAG_SPLIT: u8 = 16;
/// Offset symbols hold the three bits below the top one, not the low three.
pub(crate) const FLAG_HIGH: u8 = 32;

/// In blocks that follow each other, chunks with [`FLAG_SMALL`] have another
/// layout, with this set if the block goes on after the chunk and with the mode of
/// the literals from bit [`MODE_AT`] on.
pub(crate) const FLAG_MORE: u8 = 16;
pub(crate) const MODE_AT: u32 = 5;

/// From this many sequences on, those chunks have their symbols in two streams.
pub(crate) const TWO_FROM: usize = 96;

/// A chunk with [`FLAG_SMALL`] has fewer sequences than this.
pub(crate) const SMALL: usize = 1024;

/// The recent offsets at the start of a block.
pub(crate) const FIRST_REPS: [u32; 3] = [1, 4, 8];

/// Command fields that mean "read a length byte".
pub(crate) const LL_MORE: u32 = 3;
pub(crate) const ML_MORE: u32 = 15;

/// Length bytes from here on take long length bytes.
pub(crate) const LONG: u32 = 224;
/// The first value that needs two, then four, long length bytes.
const LONG2: u32 = LONG + (16 << 8);
const LONG4: u32 = LONG2 + (8 << 16);

/// Splits a length of at least [`LONG`] into its length byte, the bytes that
/// follow and how many of them count.
pub(crate) fn split_long(v: u32) -> (u8, [u8; 4], usize) {
    if v < LONG2 {
        let x = v - LONG;
        ((LONG + (x >> 8)) as u8, (x & 0xff).to_le_bytes(), 1)
    } else if v < LONG4 {
        let x = v - LONG2;
        ((240 + (x >> 16)) as u8, (x & 0xffff).to_le_bytes(), 2)
    } else {
        (255, v.to_le_bytes(), 4)
    }
}

/// The length for a length byte of at least [`LONG`]; takes its bytes from
/// the front of `longs`.
pub(crate) fn long_length(b: u32, longs: &mut &[u8]) -> Option<u32> {
    let k = match b {
        ..240 => 1,
        240..248 => 2,
        _ => 4,
    };
    let (head, rest) = longs.split_at_checked(k)?;
    *longs = rest;
    let mut w = [0; 4];
    w[..k].copy_from_slice(head);
    let x = u32::from_le_bytes(w);
    match b {
        ..240 => Some(LONG + ((b - LONG) << 8 | x)),
        240..248 => Some(LONG2 + ((b - 240) << 16 | x)),
        255 => Some(x),
        _ => None,
    }
}

/// The largest offset symbol a 64 MiB block needs.
pub(crate) const MAX_OFF_SYM: usize = (26 - 3) * 8 + 7;

/// An offset's symbol, extra bits and how many of those there are.
#[inline(always)]
pub(crate) fn split_offset(off: u32) -> (u8, u32, u32) {
    let v = off + 7;
    let n = 31 - v.leading_zeros() - 3;
    ((n << 3 | (v & 7)) as u8, (v >> 3) & ((1 << n) - 1), n)
}

/// For each offset symbol, the offset with zero extra bits, and above bit 32
/// the number of extra bits; the count is 64 for symbols that do not exist.
pub(crate) static OFFSETS: [u64; 256] = {
    let mut t = [64 << 32; 256];
    let mut s = 0;
    while s <= MAX_OFF_SYM {
        let n = s as u64 >> 3;
        t[s] = ((8 << n | (s as u64 & 7)) - 7) | n << 32;
        s += 1;
    }
    t
};

/// The same as [`split_offset`] with [`FLAG_HIGH`].
#[inline(always)]
pub(crate) fn split_offset_high(off: u32) -> (u8, u32, u32) {
    let v = off + 7;
    let n = 31 - v.leading_zeros() - 3;
    ((n << 3 | (v >> n & 7)) as u8, v & ((1 << n) - 1), n)
}

/// [`OFFSETS`] with [`FLAG_HIGH`].
pub(crate) static OFFSETS_HIGH: [u64; 256] = {
    let mut t = [64 << 32; 256];
    let mut s = 0;
    while s <= MAX_OFF_SYM {
        let n = s as u64 >> 3;
        t[s] = (((8 | (s as u64 & 7)) << n) - 7) | n << 32;
        s += 1;
    }
    t
};

/// What the decoder needs to know about a command, packed for few loads:
/// byte 0 literal count, byte 1 match length less the shortest, bytes 2 and 3
/// masks for their length bytes, then one bit each, 8 apart, for "takes a
/// length byte" (twice) and "takes a new offset".
pub(crate) static COMMANDS: [u64; 256] = {
    let mut t = [0; 256];
    let mut c = 0;
    while c < 256 {
        let ll = c as u64 & 3;
        let ml = c as u64 >> 2 & 15;
        let (lx, mx) = (ll == LL_MORE as u64, ml == ML_MORE as u64);
        t[c] = ll
            | ml << 8
            | (lx as u64 * 255) << 16
            | (mx as u64 * 255) << 24
            | (lx as u64) << 32
            | (mx as u64) << 40
            | ((c >> 6 == 3) as u64) << 48;
        c += 1;
    }
    t
};

#[inline(always)]
pub(crate) fn command(ll: u32, ml: u32, kind: u32) -> u8 {
    (ll.min(LL_MORE) | (ml - MIN_MATCH as u32).min(ML_MORE) << 2 | kind << 6) as u8
}

/// Copies 32 bytes.
///
/// # Safety
/// Both ranges must be valid.
#[inline(always)]
pub(crate) unsafe fn copy32(from: *const u8, to: *mut u8) {
    // SAFETY: the caller vouches for both.
    unsafe {
        let v = from.cast::<[u8; 32]>().read_unaligned();
        to.cast::<[u8; 32]>().write_unaligned(v);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::Coder;
    use crate::huff;
    use crate::lzdec::Decoder;
    use crate::parse::MAX_LEVEL;
    use crate::testrng::Rng;

    pub(crate) fn noise(r: &mut Rng, n: usize) -> Vec<u8> {
        (0..n).map(|_| r.next() as u8).collect()
    }

    /// Inputs that between them reach every part of the format.
    pub(crate) fn corpus() -> Vec<Vec<u8>> {
        let mut r = Rng::new(5);
        let words: [&[u8]; 10] = [
            b"alpha", b"beta", b"gamma", b"delta", b"pact", b"zstd", b" ", b"\n", b"{", b"}",
        ];
        let mut mixed = Vec::new();
        while mixed.len() < 200_000 {
            mixed.extend_from_slice(words[r.below(10) as usize]);
        }
        // Matches and literal runs of lengths around every limit.
        let mut long = Vec::new();
        for n in [17, 18, 226, 227, 241, 242, 4336, 4340, 70_000, 530_000] {
            for m in [n, n + 1] {
                long.extend(noise(&mut r, m));
                let from = r.below((long.len() - m + 1) as u32) as usize;
                long.extend_from_within(from..from + m);
                long.push(b'.');
            }
        }
        // A picture-like slope, where delta literals win.
        let slope = (0..150_000u32)
            .map(|i| (i % 300 + i / 300 * 7 + r.below(3)) as u8)
            .collect();
        // Records that differ in one field.
        let mut records = Vec::new();
        for i in 0..8000u32 {
            records.extend_from_slice(b"id=");
            records.extend_from_slice(&(i * 7).to_le_bytes());
            records.extend_from_slice(&[0, 0, r.below(3) as u8, b'|', b'x', b'y']);
        }
        // Repeats at every short distance.
        let mut tight = Vec::new();
        for off in 1..70 {
            let p = noise(&mut r, off);
            tight.extend(p.iter().cycle().take(off + 3 * off + r.below(90) as usize));
        }
        vec![
            vec![],
            vec![1],
            b"abc".to_vec(),
            vec![7; 63],
            vec![7; 64],
            vec![7; 300_000],
            noise(&mut r, 50_000),
            b"the quick brown fox jumps over the lazy dog. ".repeat(2000),
            mixed,
            long,
            slope,
            records,
            tight,
            include_bytes!("lzdec.rs").to_vec(),
        ]
    }

    #[test]
    fn round_trips_every_level() {
        let mut decoders = [Decoder::default(), Decoder::default().plain()];
        for level in 1..=MAX_LEVEL {
            let mut e = Coder::new(level);
            let mut plain = Coder::new(level).plain();
            for (i, src) in corpus().iter().enumerate() {
                // No more room than raw bytes take: nobody may ask for it.
                let mut enc = Vec::with_capacity(src.len() + 1);
                enc.push(b'x');
                let (at, mut same) = (enc.as_ptr(), Vec::new());
                let shrank = e.encode(&mut enc, src, src.len()).is_some();
                let typ = plain.encode(&mut same, src, src.len());
                assert_eq!(typ.is_some(), shrank);
                assert_eq!(enc[1..], same, "level {level} case {i}");
                assert_eq!(enc.as_ptr(), at, "level {level} case {i}");
                assert_eq!(enc.len() > 1, shrank);
                if !shrank {
                    continue;
                }
                assert!(same.len() < src.len());
                for d in &mut decoders {
                    let mut out = vec![0; src.len()];
                    d.decode(&mut out, 0, &same)
                        .unwrap_or_else(|_| panic!("level {level} case {i}"));
                    assert!(out == *src, "level {level} case {i}");
                    // The length has to be right.
                    assert!(d.decode(&mut out[1..], 0, &same).is_err());
                    out.push(0);
                    assert!(d.decode(&mut out, 0, &same).is_err());
                }
            }
        }
    }

    #[test]
    fn random_round_trips() {
        let mut r = Rng::new(13);
        let mut d = Decoder::default();
        let mut encoders: Vec<_> = (1..=MAX_LEVEL).map(Coder::new).collect();
        for case in 0..3000 {
            let n = r.below(5000) as usize;
            let alpha = 1 + r.below(8);
            let mut src: Vec<u8> = (0..n).map(|_| r.below(alpha) as u8).collect();
            if n > 100 && r.below(2) == 0 {
                let (a, b) = (r.below(n as u32 / 2) as usize, n / 2);
                src.copy_within(a..a + n / 4, b);
            }
            let mut enc = Vec::new();
            let e = &mut encoders[case % MAX_LEVEL as usize];
            if e.encode(&mut enc, &src, n).is_none() {
                continue;
            }
            let mut out = vec![0; n];
            d.decode(&mut out, 0, &enc).expect("decode");
            assert_eq!(out, src);
        }
    }

    /// A last chunk of a few bytes: short copies of its literals must not go
    /// past the end of the input.
    #[test]
    fn tiny_last_chunks() {
        let mut r = Rng::new(17);
        let mut decoders = [Decoder::default(), Decoder::default().plain()];
        for level in 1..=7 {
            let mut e = Coder::new(level);
            for case in 0..40 {
                // Repeats until just after a chunk ends, then two short runs.
                let part = noise(&mut r, 1000);
                let n = CHUNK + r.below(64) as usize;
                let mut src: Vec<u8> = part.iter().cycle().take(n).copied().collect();
                for b in [7, 9] {
                    src.resize(src.len() + 60 + r.below(60) as usize, b);
                }
                let mut enc = Vec::new();
                assert!(e.encode(&mut enc, &src, src.len()).is_some());
                let enc = enc.into_boxed_slice();
                for d in &mut decoders {
                    let mut out = vec![0; src.len()];
                    d.decode(&mut out, 0, &enc)
                        .unwrap_or_else(|_| panic!("level {level} case {case}"));
                    assert!(out == src, "level {level} case {case}");
                }
            }
        }
    }

    /// Damaged blocks must not panic, and both decoders must agree on them.
    #[test]
    fn damage_is_harmless() {
        let mut r = Rng::new(11);
        let (mut d, mut plain) = (Decoder::default(), Decoder::default().plain());
        let mut seeds = Vec::new();
        for level in [1, 2, 3, 5, 8] {
            let mut e = Coder::new(level);
            for src in &corpus()[3..] {
                let src = &src[..src.len().min(20_000)];
                let mut enc = Vec::new();
                if e.encode(&mut enc, src, src.len()).is_some() {
                    seeds.push((enc, src.len()));
                }
            }
        }
        for _ in 0..20_000 {
            let (seed, n) = &seeds[r.below(seeds.len() as u32) as usize];
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                // The numbers at the front matter most.
                let far = if r.below(2) == 0 { 16 } else { src.len() };
                let at = r.below(far.min(src.len()) as u32) as usize;
                src[at] = r.next() as u8;
            }
            if r.below(4) == 0 {
                src.truncate(r.below(src.len() as u32) as usize);
            }
            let (mut a, mut b) = (vec![0; *n], vec![0; *n]);
            let result = d.decode(&mut a, 0, &src);
            assert_eq!(result, plain.decode(&mut b, 0, &src));
            assert!(result.is_err() || a == b);
        }
    }

    /// A chunk at the end of a block with few literals and few bytes after
    /// them. Copies must not read past the end, not even copies of nothing.
    /// Debug builds and sanitizers check that.
    #[test]
    fn few_literals_at_the_end() {
        let mut decoders = [Decoder::default(), Decoder::default().plain()];
        for n in 0..40 {
            for ll in 0..3.min(n + 1) {
                let mut src = vec![0, 100, 0];
                huff::raw(&mut src, &[200; 100]);
                // Two matches at the offset that blocks start with, 1.
                src.extend([0, n, 2]);
                let lits: Vec<u8> = (0..n).collect();
                huff::raw(&mut src, &lits);
                // No new offsets, one length byte and no long lengths.
                src.extend([0, 1, 0]);
                huff::raw(&mut src, &[command(ll as u32, 17, 0), command(0, 218, 0)]);
                huff::raw(&mut src, &[218 - 18]);
                huff::raw(&mut src, &[]);
                src.push(0);
                let src = src.into_boxed_slice();

                let (used, rest) = lits.split_at(ll as usize);
                let mut want = [&[200; 100], used].concat();
                want.resize(want.len() + 17 + 218, *want.last().unwrap());
                want.extend_from_slice(rest);
                for d in &mut decoders {
                    let mut out = vec![0; want.len()];
                    d.decode(&mut out, 0, &src).expect("valid");
                    assert!(out == want, "{n} {ll}");
                }
            }
        }
    }

    #[test]
    fn lengths_invert() {
        let mut v = LONG;
        while v < 1 << 27 {
            let (b, more, n) = split_long(v);
            let mut longs = &more[..n];
            assert_eq!(long_length(b as u32, &mut longs), Some(v));
            assert!(longs.is_empty());
            assert_eq!(long_length(b as u32, &mut &more[..n - 1]), None);
            v += 1 + v / 1000;
        }
        for v in [LONG2 - 1, LONG2, LONG4 - 1, LONG4] {
            let (b, more, n) = split_long(v);
            assert_eq!(long_length(b as u32, &mut &more[..n]), Some(v));
        }
    }

    #[test]
    fn offsets_invert() {
        let mut off = 1u32;
        while off <= 1 << 26 {
            let (sym, extra, bits) = split_offset(off);
            let t = OFFSETS[sym as usize];
            assert_eq!((t >> 32) as u32, bits);
            assert_eq!(t as u32 + (extra << 3), off);
            let (sym, extra, bits) = split_offset_high(off);
            let t = OFFSETS_HIGH[sym as usize];
            assert_eq!((t >> 32) as u32, bits);
            assert_eq!(t as u32 + extra, off);
            off += 1 + off / 1000;
        }
        assert!(OFFSETS[255] >> 32 == 64);
    }
}
