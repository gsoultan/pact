//! pact is a lossless general-purpose compressor.
//!
//! ```
//! let data = b"hello hello hello hello".repeat(100);
//! let frame = pact::compress(&data, &pact::Options::default());
//! assert_eq!(pact::decompress(&frame, &pact::Options::default()).unwrap(), data);
//! ```
//!
//! A frame is the magic `PACT`, a version byte, a flags byte and the log2 of
//! the largest block, then blocks, then an end byte `0xFF`. Each block is a
//! type byte (0 raw, 1 lz), the varint raw length, the varint coded length, the
//! coded bytes and, when flag bit 0 is set, the CRC-32C of the raw bytes.
//! Blocks are independent, so both directions run them on many threads. See
//! `docs/format.md` for the full layout.

#![forbid(unsafe_code)]

mod bitio;
mod fse;
mod lz;
#[cfg(test)]
mod testrng;
mod varint;

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The fastest level.
pub const MIN_LEVEL: u32 = 1;
/// The level used when [`Options::level`] is 0.
pub const DEFAULT_LEVEL: u32 = 3;
/// The strongest level.
pub const MAX_LEVEL: u32 = lz::MAX_LEVEL;

const MAGIC: &[u8; 4] = b"PACT";
const VERSION: u8 = 1;
const FLAG_CHECKSUM: u8 = 1;
const BLOCK_RAW: u8 = 0;
const BLOCK_LZ: u8 = 1;
const END_MARK: u8 = 0xFF;
const DEFAULT_BLOCK_LOG: u32 = 22; // 4 MiB
const MIN_BLOCK_LOG: u32 = 16;
const MAX_BLOCK_LOG: u32 = 26;

/// Why a frame could not be decompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The input is not a valid pact frame, or is larger than allowed.
    Corrupt,
    /// A block's bytes do not match its checksum.
    Checksum,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Corrupt => "pact: corrupt input",
            Error::Checksum => "pact: checksum mismatch",
        })
    }
}

impl std::error::Error for Error {}

/// Settings for [`compress`] and [`decompress`].
#[derive(Debug, Clone)]
pub struct Options {
    /// 1 to [`MAX_LEVEL`]; 0 means [`DEFAULT_LEVEL`].
    pub level: u32,
    /// Threads to use; 0 means all available.
    pub threads: usize,
    /// Add a CRC-32C to every block.
    pub checksum: bool,
    /// log2 of the block size, 16 to 26; 0 means 22 (4 MiB).
    pub block_log: u32,
    /// The most bytes [`decompress`] will produce; 0 means 1 GiB.
    pub max_output: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            level: 0,
            threads: 0,
            checksum: true,
            block_log: 0,
            max_output: 0,
        }
    }
}

impl Options {
    /// Options for a level, with every other setting at its default.
    pub fn level(level: u32) -> Self {
        Options {
            level,
            ..Self::default()
        }
    }

    fn level_or_default(&self) -> u32 {
        if self.level == 0 {
            DEFAULT_LEVEL
        } else {
            self.level.min(MAX_LEVEL)
        }
    }

    fn threads_or_default(&self) -> usize {
        if self.threads > 0 {
            self.threads
        } else {
            std::thread::available_parallelism().map_or(1, |n| n.get())
        }
    }

    fn block_log_or_default(&self) -> u32 {
        if self.block_log == 0 {
            DEFAULT_BLOCK_LOG
        } else {
            self.block_log.clamp(MIN_BLOCK_LOG, MAX_BLOCK_LOG)
        }
    }

    fn max_output_or_default(&self) -> usize {
        if self.max_output == 0 {
            1 << 30
        } else {
            self.max_output
        }
    }
}

/// Runs `f(i)` for every `i < n` on up to `threads` threads, giving each
/// thread its own state from `init`.
fn parallel<S>(
    n: usize,
    threads: usize,
    init: impl Fn() -> S + Sync,
    f: impl Fn(&mut S, usize) + Sync,
) {
    let threads = threads.min(n);
    if threads <= 1 {
        let mut s = init();
        (0..n).for_each(|i| f(&mut s, i));
        return;
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut s = init();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    f(&mut s, i);
                }
            });
        }
    });
}

/// Compresses `src` into a new frame.
pub fn compress(src: &[u8], opt: &Options) -> Vec<u8> {
    let mut dst = Vec::with_capacity(src.len() / 2 + 64);
    compress_into(&mut dst, src, opt);
    dst
}

/// Appends the frame for `src` to `dst`.
pub fn compress_into(dst: &mut Vec<u8>, src: &[u8], opt: &Options) {
    let level = opt.level_or_default();
    let block_log = opt.block_log_or_default();
    let flags = if opt.checksum { FLAG_CHECKSUM } else { 0 };
    dst.extend_from_slice(MAGIC);
    dst.extend_from_slice(&[VERSION, flags, block_log as u8]);

    let bs = 1usize << block_log;
    let chunks: Vec<&[u8]> = src.chunks(bs).collect();
    let write_block = |e: &mut lz::Encoder, raw: &[u8], out: &mut Vec<u8>| {
        let at = out.len();
        out.push(BLOCK_LZ);
        varint::put(out, raw.len() as u64);
        let mut body = Vec::with_capacity(raw.len() / 2);
        if e.encode(&mut body, raw) {
            varint::put(out, body.len() as u64);
            out.extend_from_slice(&body);
        } else {
            out[at] = BLOCK_RAW;
            varint::put(out, raw.len() as u64);
            out.extend_from_slice(raw);
        }
        if flags & FLAG_CHECKSUM != 0 {
            out.extend_from_slice(&crc32c::crc32c(raw).to_le_bytes());
        }
    };

    let threads = opt.threads_or_default();
    if threads <= 1 || chunks.len() <= 1 {
        let mut e = lz::Encoder::new(level);
        for raw in &chunks {
            write_block(&mut e, raw, dst);
        }
    } else {
        let outs: Vec<Mutex<Vec<u8>>> = chunks.iter().map(|_| Mutex::new(Vec::new())).collect();
        parallel(
            chunks.len(),
            threads,
            || lz::Encoder::new(level),
            |e, i| {
                let mut out = Vec::new();
                write_block(e, chunks[i], &mut out);
                *outs[i].lock().unwrap() = out;
            },
        );
        for o in outs {
            dst.extend_from_slice(&o.into_inner().unwrap());
        }
    }
    dst.push(END_MARK);
}

struct BlockRef<'a> {
    typ: u8,
    raw: usize,
    body: &'a [u8],
    crc: Option<u32>,
}

/// Decompresses a frame into a new vector.
pub fn decompress(src: &[u8], opt: &Options) -> Result<Vec<u8>, Error> {
    let mut dst = Vec::new();
    decompress_into(&mut dst, src, opt)?;
    Ok(dst)
}

/// Appends the bytes coded in the frame `src` to `dst`. On error, `dst` is
/// left as it was.
pub fn decompress_into(dst: &mut Vec<u8>, src: &[u8], opt: &Options) -> Result<(), Error> {
    if src.len() < 7 || &src[..4] != MAGIC || src[4] != VERSION {
        return Err(Error::Corrupt);
    }
    let (flags, block_log) = (src[5], src[6] as u32);
    if flags & !FLAG_CHECKSUM != 0 || !(MIN_BLOCK_LOG..=MAX_BLOCK_LOG).contains(&block_log) {
        return Err(Error::Corrupt);
    }
    let max_raw = 1u64 << block_log;
    let max_out = opt.max_output_or_default();
    let mut p = 7;
    let mut blocks = Vec::new();
    let mut total = 0usize;
    loop {
        let typ = *src.get(p).ok_or(Error::Corrupt)?;
        p += 1;
        if typ == END_MARK {
            break;
        }
        if typ != BLOCK_RAW && typ != BLOCK_LZ {
            return Err(Error::Corrupt);
        }
        let (raw, k) = varint::get(&src[p..]).ok_or(Error::Corrupt)?;
        if raw > max_raw {
            return Err(Error::Corrupt);
        }
        p += k;
        let (cl, k) = varint::get(&src[p..]).ok_or(Error::Corrupt)?;
        p += k;
        if cl > (src.len() - p) as u64 {
            return Err(Error::Corrupt);
        }
        let body = &src[p..p + cl as usize];
        p += cl as usize;
        let raw = raw as usize;
        if typ == BLOCK_RAW && body.len() != raw {
            return Err(Error::Corrupt);
        }
        let crc = if flags & FLAG_CHECKSUM != 0 {
            let c = src.get(p..p + 4).ok_or(Error::Corrupt)?;
            p += 4;
            Some(u32::from_le_bytes(c.try_into().unwrap()))
        } else {
            None
        };
        total += raw;
        if total > max_out {
            return Err(Error::Corrupt);
        }
        blocks.push(BlockRef {
            typ,
            raw,
            body,
            crc,
        });
    }
    if p != src.len() {
        return Err(Error::Corrupt);
    }

    let base = dst.len();
    dst.resize(base + total, 0);
    let mut outs: Vec<Mutex<&mut [u8]>> = Vec::with_capacity(blocks.len());
    let mut rest = &mut dst[base..];
    for b in &blocks {
        let (head, tail) = rest.split_at_mut(b.raw);
        outs.push(Mutex::new(head));
        rest = tail;
    }
    let decode = |d: &mut lz::Decoder, i: usize| -> Result<(), Error> {
        let b = &blocks[i];
        let mut out = outs[i].lock().unwrap();
        if b.typ == BLOCK_RAW {
            out.copy_from_slice(b.body);
        } else {
            d.decode(&mut out, b.body)?;
        }
        match b.crc {
            Some(c) if crc32c::crc32c(&out) != c => Err(Error::Checksum),
            _ => Ok(()),
        }
    };
    let errs: Vec<Mutex<Result<(), Error>>> = blocks.iter().map(|_| Mutex::new(Ok(()))).collect();
    parallel(
        blocks.len(),
        opt.threads_or_default(),
        lz::Decoder::default,
        |d, i| {
            *errs[i].lock().unwrap() = decode(d, i);
        },
    );
    drop(outs);
    for e in errs {
        if let Err(err) = e.into_inner().unwrap() {
            dst.truncate(base);
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    fn sample() -> Vec<u8> {
        let mut r = Rng::new(7);
        let mut src: Vec<u8> = (0..300_000)
            .map(|_| b"abcdefgh"[r.below(8) as usize])
            .collect();
        src.copy_within(..50_000, 100_000);
        src
    }

    #[test]
    fn frame_round_trips() {
        let src = sample();
        let opts = [
            Options::default(),
            Options {
                level: 1,
                block_log: 16,
                ..Options::default()
            },
            Options {
                level: 9,
                checksum: false,
                threads: 1,
                ..Options::default()
            },
        ];
        for o in &opts {
            for input in [&[][..], &[1, 2, 3][..], &src[..]] {
                let enc = compress(input, o);
                let mut out = b"x".to_vec();
                decompress_into(&mut out, &enc, &Options::default()).unwrap();
                assert_eq!(&out[1..], input);
                assert_eq!(out[0], b'x');
            }
        }
    }

    #[test]
    fn catches_corruption() {
        let mut enc = compress(&b"hello world ".repeat(1000), &Options::default());
        let n = enc.len();
        enc[n - 3] ^= 1;
        assert!(decompress(&enc, &Options::default()).is_err());
    }

    #[test]
    fn respects_max_output() {
        let enc = compress(&vec![0; 1 << 20], &Options::default());
        let o = Options {
            max_output: 1000,
            ..Options::default()
        };
        assert_eq!(decompress(&enc, &o), Err(Error::Corrupt));
    }

    #[test]
    fn garbage_never_panics() {
        let mut r = Rng::new(17);
        let seed = compress(
            &sample()[..20_000],
            &Options {
                block_log: 16,
                ..Options::default()
            },
        );
        let o = Options {
            max_output: 1 << 22,
            threads: 1,
            ..Options::default()
        };
        for _ in 0..5000 {
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                let at = r.below(src.len() as u32) as usize;
                src[at] = r.next() as u8;
            }
            let _ = decompress(&src, &o);
        }
    }
}
