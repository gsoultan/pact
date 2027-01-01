//! Decoder for the chunks of level 1; see `near` for their format.
//!
//! Like `lzdec` it unpacks a batch of commands into lengths and offsets
//! without a branch on any of them, then copies. That beats doing both at
//! once by a quarter: when the CPU guesses wrong about a copy, nothing but
//! copies is thrown away. All parts of a chunk are read where they are in the
//! input, so this needs no buffers.

use crate::Error;
use crate::cpu::{READ_AHEAD, WRITE_AHEAD, will_read, will_write};
use crate::lz::{FLAG_SMALL, LONG, copy32, long_length};
use crate::lzdec::{BIG, copy16, repeat};
use crate::near::{HEAD, LL, ML, NEW, fields};
use crate::varint;

/// Sequences unpacked at a time.
const BATCH: usize = 256;
/// Bytes past the end of a copy that it may write.
const OUT_SLACK: usize = 64;
/// And read, if it copies literals.
const LIT_SLACK: usize = 32;
/// What no other number in a head can be above.
const MOST: usize = 1 << 24;
/// Offsets go up to this. From here on in a block all of them are valid.
const FAR: usize = 1 << 16;

/// Unpacked sequences.
struct Batch {
    /// Literal count and match length, or [`BIG`] for those in `big`.
    len: [[u8; 2]; BATCH],
    /// Offsets less one.
    off: [u16; BATCH],
    /// Lengths that do not fit a byte, in order.
    big: [u32; 2 * BATCH],
    n_big: usize,
}

/// Totals of a batch. [`BIG`] counts as just that.
struct Sums {
    lits: usize,
    /// Literals and matches.
    total: usize,
    /// How many matches are longer than 32 bytes.
    long: usize,
}

/// The parts of a chunk. All but the commands go on to the end of the input,
/// so that more may be read than is used.
struct Parts<'a> {
    lits: &'a [u8],
    lens: &'a [u8],
    /// From two bytes before the first offset.
    offs: &'a [u8],
    longs: &'a [u8],
    cmds: &'a [u8],
    n_lits: usize,
    n_lens: usize,
    n_offs: usize,
}

/// Where unpacking has got to, in bytes.
struct Cursor {
    lens: usize,
    offs: usize,
}

/// Decodes the chunk at `src[p..]` to `out[op..]`. Returns where both end.
pub(crate) fn chunk(
    fast_x86: bool,
    out: &mut [u8],
    op: usize,
    src: &[u8],
    p: usize,
) -> Result<(usize, usize), Error> {
    let (lits, counts) = if src[p] & FLAG_SMALL != 0 {
        let (mut counts, mut at) = ([0; 5], p + 1);
        for c in &mut counts {
            let (v, k) = varint::get(&src[at..]).ok_or(Error::Corrupt)?;
            if v > MOST as u64 {
                return Err(Error::Corrupt);
            }
            *c = v as usize;
            at += k;
        }
        (at, counts)
    } else {
        let head: &[u8; HEAD] = src[p..].first_chunk().ok_or(Error::Corrupt)?;
        let u24 = |i: usize| u32::from_le_bytes([head[i], head[i + 1], head[i + 2], 0]) as usize;
        let n_lits = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
        (p + HEAD, [n_lits, u24(5), u24(8), u24(11), u24(14)])
    };
    let [n_lits, n_lens, n_offs, n_longs, n_seqs] = counts;
    if n_lits > src.len() || n_lits + n_seqs == 0 {
        return Err(Error::Corrupt);
    }
    let lens = lits + n_lits;
    let offs = lens + n_lens;
    let longs = offs + 2 * n_offs;
    let cmds = longs + n_longs;
    let end = cmds + n_seqs;
    if end > src.len() {
        return Err(Error::Corrupt);
    }
    let c = Parts {
        lits: &src[lits..],
        lens: &src[lens..],
        offs: &src[offs - 2..],
        longs: &src[longs..cmds],
        cmds: &src[cmds..end],
        n_lits,
        n_lens,
        n_offs,
    };
    let (op, used) = match fast_x86 {
        // SAFETY: `fast_x86` is set only on CPUs with these features.
        #[cfg(target_arch = "x86_64")]
        true => unsafe { run_x86(out, op, c) },
        _ => run::<Plain>(out, op, c),
    }?;
    let rest = src[lits..lens].get(used..).ok_or(Error::Corrupt)?;
    out.get_mut(op..op + rest.len())
        .ok_or(Error::Corrupt)?
        .copy_from_slice(rest);
    Ok((op + rest.len(), end))
}

/// The parts of the decoder that have a version for newer CPUs.
trait Kernel {
    /// Unpacks `cmds`, at most [`BATCH`], into `b`.
    fn unpack(cmds: &[u8], c: &mut Parts, at: &mut Cursor, b: &mut Batch) -> Result<(), Error>;

    /// Sums up the first `n` sequences. Those after may change.
    fn sums(b: &mut Batch, n: usize) -> Sums;

    /// Repeats the `off`-byte pattern before `dst`, for `off` below 16, until
    /// `n` bytes are written; up to 15 more may be.
    ///
    /// # Safety
    /// `dst - off` to `dst + n + 16` must be valid, and `off` not 0.
    unsafe fn repeat(dst: *mut u8, off: usize, n: usize);
}

/// Runs a chunk's sequences. Returns where the output ends and how many
/// literals they used.
#[inline(always)]
fn run<K: Kernel>(out: &mut [u8], mut op: usize, mut c: Parts) -> Result<(usize, usize), Error> {
    // Only this lets the offset before the first be what it may.
    if c.cmds.first().is_some_and(|&cmd| cmd < NEW) {
        return Err(Error::Corrupt);
    }
    let mut b = Batch {
        len: [[0; 2]; BATCH],
        off: [0; BATCH],
        big: [0; 2 * BATCH],
        n_big: 0,
    };
    let mut at = Cursor { lens: 0, offs: 0 };
    let mut lp = 0;
    // Where the literals and what a copy may read after them end. All of it
    // has to be there even for a copy of no literals.
    let lits_end = (c.n_lits + LIT_SLACK).min(c.lits.len());
    let out_room = out.len().saturating_sub(OUT_SLACK);
    for cmds in c.cmds.chunks(BATCH) {
        b.n_big = 0;
        // About as much of each part as a batch takes. CPUs see by themselves
        // that a part is read in order, but start anew in each part of each
        // chunk and at each page.
        for i in (READ_AHEAD..READ_AHEAD + 256).step_by(64) {
            will_read(cmds.as_ptr().wrapping_add(i));
            will_read(c.lens.as_ptr().wrapping_add(at.lens + i));
            will_read(c.offs.as_ptr().wrapping_add(at.offs + i));
            will_read(c.offs.as_ptr().wrapping_add(at.offs + i + 256));
        }
        K::unpack(cmds, &mut c, &mut at, &mut b)?;
        let n = cmds.len();
        let sums = K::sums(&mut b, n);
        // Each is below 2^28 and there are at most 512, so this fits even
        // where `usize` has 32 bits only if it is cut off.
        let big = b.big[..b.n_big].iter().map(|&v| v as u64).sum::<u64>();
        let big = big.min(1 << 28) as usize;
        let sure = op >= FAR
            && op + sums.total + big <= out_room
            && lp + sums.lits + big + LIT_SLACK <= lits_end;
        let to = &mut *out;
        // Copies of 64 bytes cost a little each, and save a branch that is
        // hard to foresee where many matches are longer than 32.
        let wide = sums.long > n / 4;
        // SAFETY: with `SURE`, offsets and room were checked just now.
        (op, lp) = unsafe {
            match (sure, b.n_big > 0, wide) {
                (true, false, false) => {
                    copy::<K, true, false, false>(to, op, &c, lp, lits_end, &b, n)
                }
                (true, false, true) => {
                    copy::<K, true, false, true>(to, op, &c, lp, lits_end, &b, n)
                }
                (true, true, _) => copy::<K, true, true, true>(to, op, &c, lp, lits_end, &b, n),
                (false, _, _) => copy::<K, false, true, false>(to, op, &c, lp, lits_end, &b, n),
            }
        }?;
    }
    if at.lens != c.n_lens || at.offs != 2 * c.n_offs || !c.longs.is_empty() {
        return Err(Error::Corrupt);
    }
    Ok((op, lp))
}

/// Runs the first `n` sequences of a batch. The output is at `op`, and `lp`
/// literals are used already. Returns both as they are after it. Without
/// `BIG_TOO` no length is [`BIG`]. With `WIDE`, matches are copied 64 bytes at
/// a time.
///
/// # Safety
/// `lits_end` must not be past the end of `c.lits`. With `SURE`, `op` must be at
/// least [`FAR`], and the batch must end [`OUT_SLACK`] before the end of `out`
/// and use no literals past [`LIT_SLACK`] before `lits_end`.
#[inline(always)]
unsafe fn copy<K: Kernel, const SURE: bool, const BIG_TOO: bool, const WIDE: bool>(
    out: &mut [u8],
    mut op: usize,
    c: &Parts,
    mut lp: usize,
    lits_end: usize,
    b: &Batch,
    n: usize,
) -> Result<(usize, usize), Error> {
    let out_room = out.len().saturating_sub(OUT_SLACK);
    let mut base = out.as_mut_ptr();
    let mut bigs = b.big[..b.n_big].iter();
    for (&[ll, ml], &off) in b.len[..n].iter().zip(&b.off[..n]) {
        let (mut ll, mut ml, off) = (ll as usize, ml as usize, off as usize + 1);
        if BIG_TOO && ll.max(ml) == BIG as usize {
            if ll == BIG as usize {
                ll = *bigs.next().ok_or(Error::Corrupt)? as usize;
            }
            if ml == BIG as usize {
                ml = *bigs.next().ok_or(Error::Corrupt)? as usize;
            }
        }
        let mid = op + ll;
        let end = mid + ml;
        if !SURE && (end > out_room || lp + ll + LIT_SLACK > lits_end || off > mid) {
            careful(out, op, &c.lits[..c.n_lits], lp, ll, ml, off)?;
            base = out.as_mut_ptr();
            op = end;
            lp += ll;
            continue;
        }
        debug_assert!(end <= out_room && lp + ll + LIT_SLACK <= c.lits.len() && off <= mid);
        // SAFETY: the copies below write at most 64 bytes past `mid` or `end`,
        // where OUT_SLACK bytes are. They read from `mid - off`, which is not
        // before the output, and less than 32 literals past `lp + ll`, where
        // LIT_SLACK are.
        unsafe {
            let (from, to) = (c.lits.as_ptr().add(lp), base.add(op));
            will_write(to.wrapping_add(WRITE_AHEAD));
            will_read(from.wrapping_add(READ_AHEAD));
            copy32(from, to);
            if ll > 32 {
                let mut i = 32;
                while i < ll {
                    will_write(to.wrapping_add(WRITE_AHEAD + i));
                    copy32(from.add(i), to.add(i));
                    i += 32;
                }
            }
            let to = base.add(mid);
            if off < 16 {
                K::repeat(to, off, ml);
            } else {
                // Two halves each, for offsets below 32.
                let from = to.sub(off).cast_const();
                let step = if WIDE { 64 } else { 32 };
                let mut i = 0;
                loop {
                    copy16(from.add(i), to.add(i));
                    copy16(from.add(i + 16), to.add(i + 16));
                    if WIDE {
                        copy16(from.add(i + 32), to.add(i + 32));
                        copy16(from.add(i + 48), to.add(i + 48));
                    }
                    i += step;
                    if i >= ml {
                        break;
                    }
                    will_write(to.wrapping_add(WRITE_AHEAD + i));
                }
            }
        }
        op = end;
        lp += ll;
    }
    Ok((op, lp))
}

/// One sequence with every byte checked, for the ends of the buffers.
#[cold]
fn careful(
    out: &mut [u8],
    op: usize,
    lits: &[u8],
    lp: usize,
    ll: usize,
    ml: usize,
    off: usize,
) -> Result<(), Error> {
    let lits = lits.get(lp..lp + ll).ok_or(Error::Corrupt)?;
    let mid = op + ll;
    if mid + ml > out.len() || off > mid {
        return Err(Error::Corrupt);
    }
    out[op..mid].copy_from_slice(lits);
    repeat(out, mid, mid + ml, off);
    Ok(())
}

/// Reads the length for a length byte of at least [`LONG`] and puts it, plus
/// `base`, in the list.
#[cold]
fn unpack_long(byte: u8, base: usize, longs: &mut &[u8], b: &mut Batch) -> Result<(), Error> {
    // No block is this long. Refusing it here keeps sums of lengths far from
    // overflow.
    const TOO_LONG: u32 = 1 << 28;
    let v = long_length(byte as u32, longs).ok_or(Error::Corrupt)?;
    if v >= TOO_LONG {
        return Err(Error::Corrupt);
    }
    b.big[b.n_big] = v + base as u32;
    b.n_big += 1;
    Ok(())
}

/// Unpacks commands `from..` one at a time, each read checked.
#[inline(always)]
fn unpack_from(
    cmds: &[u8],
    from: usize,
    c: &mut Parts,
    at: &mut Cursor,
    b: &mut Batch,
) -> Result<(), Error> {
    for (i, &cmd) in cmds.iter().enumerate().skip(from) {
        let (ll, ml, new) = fields(cmd);
        let mut lens = [ll, ml];
        for (len, base) in lens.iter_mut().zip([LL, ML]) {
            if *len as usize == base {
                let byte = *c.lens.get(at.lens).ok_or(Error::Corrupt)?;
                at.lens += 1;
                if byte as u32 >= LONG {
                    unpack_long(byte, base, &mut c.longs, b)?;
                    *len = BIG;
                } else {
                    *len += byte;
                }
            }
        }
        b.len[i] = lens;
        at.offs += 2 * new as usize;
        let off = c.offs.get(at.offs..at.offs + 2).ok_or(Error::Corrupt)?;
        b.off[i] = u16::from_le_bytes([off[0], off[1]]);
    }
    Ok(())
}

struct Plain;

impl Kernel for Plain {
    fn unpack(cmds: &[u8], c: &mut Parts, at: &mut Cursor, b: &mut Batch) -> Result<(), Error> {
        unpack_from(cmds, 0, c, at, b)
    }

    fn sums(b: &mut Batch, n: usize) -> Sums {
        let (mut lits, mut matches, mut long) = (0u32, 0u32, 0u32);
        for &[l, m] in &b.len[..n] {
            lits += l as u32;
            matches += m as u32;
            long += (m > 32) as u32;
        }
        Sums {
            lits: lits as usize,
            total: (lits + matches) as usize,
            long: long as usize,
        }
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

/// [`run`] compiled for x86-64-v3.
///
/// # Safety
/// The CPU must have AVX2, BMI1, BMI2 and POPCNT.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,popcnt")]
unsafe fn run_x86(out: &mut [u8], op: usize, c: Parts) -> Result<(usize, usize), Error> {
    run::<x86::V3>(out, op, c)
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use crate::lzdec;
    use std::arch::x86_64::*;

    /// Kernel for x86-64-v3. Its methods are only for code compiled for that.
    pub(super) struct V3;

    /// Which offset each of four sequences takes, as a shuffle of the 16-bit
    /// offsets from the last one used on, by which of the four take a new one.
    static TAKE: [[u8; 8]; 16] = {
        let mut t = [[0; 8]; 16];
        let mut new = 0;
        while new < 16 {
            let (mut at, mut i) = (0, 0);
            while i < 4 {
                at += (new >> i & 1) as u8;
                t[new][2 * i] = 2 * at;
                t[new][2 * i + 1] = 2 * at + 1;
                i += 1;
            }
            new += 1;
        }
        t
    };

    impl Kernel for V3 {
        /// Works on four sequences at a time: PDEP spreads the fields of the
        /// commands, and drops the length bytes into the places that take one.
        #[inline(always)]
        fn unpack(cmds: &[u8], c: &mut Parts, at: &mut Cursor, b: &mut Batch) -> Result<(), Error> {
            /// Multiplies a 16-bit pattern into all four lanes.
            const LANES: u64 = 0x0001_0001_0001_0001;
            /// Where the fields of a command go: the literals to the low byte,
            /// the match to the high one. Its top bit is dropped later.
            const FIELDS: u64 = 0x8f07 * LANES;
            // Four sequences take up to 8 length bytes and 4 offsets, and 8
            // bytes and 8 offsets are read.
            let room = c.lens.len().min(c.offs.len());
            let n = match at.lens.max(at.offs) + 2 * BATCH + 16 <= room {
                true => cmds.len() & !3,
                false => 0,
            };
            let (mut lens_at, mut offs_at) = (at.lens, at.offs);
            // SAFETY: only used in code compiled for x86-64-v3. `i + 4 <= n`,
            // which is at most BATCH, keeps the loads of commands and the
            // stores in bounds. Both cursors move by at most 8 for every four
            // sequences, and there were 2 * BATCH + 16 bytes left.
            unsafe {
                let mut i = 0;
                while i < n {
                    let four = cmds.as_ptr().add(i).cast::<u32>().read_unaligned();
                    let len = _pdep_u64(four as u64, FIELDS) & (0x0f07 * LANES);
                    // 1 in each byte whose field is all ones.
                    let more =
                        (len + LANES) >> 3 & LANES | (len + (LANES << 8)) >> 4 & (LANES << 8);
                    let bytes = c.lens.as_ptr().add(lens_at).cast::<u64>();
                    let x = _pdep_u64(bytes.read_unaligned(), more * 255);
                    let long = x & x << 1 & x << 2 & (0x8080 * LANES);
                    let x = x & !((long >> 7) * 255);
                    let mut len = len + (4 << 8) * LANES + x;
                    if long != 0 {
                        // The bytes were consumed in this order.
                        let mut left = long;
                        while left != 0 {
                            let j = left.trailing_zeros() / 8;
                            let nth = (more & ((1 << (8 * j)) - 1)).count_ones() as usize;
                            let byte = c.lens[lens_at + nth];
                            let base = if j & 1 == 0 { LL } else { ML };
                            unpack_long(byte, base, &mut c.longs, b)?;
                            len |= (BIG as u64) << (8 * j);
                            left &= left - 1;
                        }
                    }
                    lens_at += more.count_ones() as usize;
                    b.len.as_mut_ptr().add(i).cast::<u64>().write_unaligned(len);
                    let new = _pext_u32(four, 0x8080_8080) as usize;
                    let offs = _mm_loadu_si128(c.offs.as_ptr().add(offs_at).cast());
                    let take = _mm_loadl_epi64(TAKE[new].as_ptr().cast());
                    let off = _mm_shuffle_epi8(offs, take);
                    _mm_storel_epi64(b.off.as_mut_ptr().add(i).cast(), off);
                    offs_at += 2 * new.count_ones() as usize;
                    i += 4;
                }
            }
            (at.lens, at.offs) = (lens_at, offs_at);
            unpack_from(cmds, n, c, at, b)
        }

        #[inline(always)]
        fn sums(b: &mut Batch, n: usize) -> Sums {
            b.len[n..n.next_multiple_of(16)].fill([0; 2]);
            // SAFETY: only used in code compiled for x86-64-v3, and each load
            // is of 16 sequences.
            unsafe {
                let none = _mm256_setzero_si256();
                let (mut lits, mut total, mut long) = (none, none, none);
                for s in b.len[..n.next_multiple_of(16)].as_chunks::<16>().0 {
                    let v = _mm256_loadu_si256(s.as_ptr().cast());
                    let l = _mm256_and_si256(v, _mm256_set1_epi16(0xff));
                    lits = _mm256_add_epi64(lits, _mm256_sad_epu8(l, none));
                    total = _mm256_add_epi64(total, _mm256_sad_epu8(v, none));
                    // Only the high bytes are looked at, which are unsigned.
                    let m = _mm256_srli_epi16::<8>(v);
                    long = _mm256_sub_epi16(long, _mm256_cmpgt_epi16(m, _mm256_set1_epi16(32)));
                }
                let long = _mm256_sad_epu8(long, none);
                let sum = |v| {
                    let v =
                        _mm_add_epi64(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
                    (_mm_cvtsi128_si64(v) + _mm_extract_epi64::<1>(v)) as usize
                };
                Sums {
                    lits: sum(lits),
                    total: sum(total),
                    long: sum(long),
                }
            }
        }

        #[inline(always)]
        unsafe fn repeat(dst: *mut u8, off: usize, n: usize) {
            // SAFETY: as promised by the caller.
            unsafe { <lzdec::x86::V3 as lzdec::Kernel>::repeat(dst, off, n) }
        }
    }
}
