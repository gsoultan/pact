//! pressa is a fast lossless general-purpose compressor.
//!
//! ```
//! let data = b"hello hello hello hello".repeat(100);
//! let frame = pressa::compress(&data, &pressa::Options::default());
//! assert_eq!(pressa::decompress(&frame, &pressa::Options::default()).unwrap(), data);
//! ```
//!
//! For repeated work without allocation, keep a [`Compressor`] and a
//! [`Decompressor`] and give them buffers you reuse:
//!
//! ```
//! let data = b"hello hello hello hello".repeat(100);
//! let mut c = pressa::Compressor::new(3);
//! let mut frame = Vec::with_capacity(pressa::compress_bound(data.len()));
//! c.compress_into(&data, &mut frame); // no allocation once warmed up
//!
//! let mut d = pressa::Decompressor::new();
//! let mut out = vec![0u8; pressa::content_size(&frame).unwrap() as usize];
//! let n = d.decompress_to_slice(&frame, &mut out).unwrap();
//! assert_eq!(&out[..n], &data[..]);
//! ```
//!
//! For data that arrives in pieces, such as a network transfer, the
//! [`stream`] module wraps any [`std::io::Write`] or [`std::io::Read`].
//!
//! A frame is the magic `PAC`, a byte with the version, two flags and the size of
//! the largest block, the content size (unless a flag says it is unknown), and
//! then blocks. Each block is a type byte (0 raw, 3 bwt, 4 lz, 5 deep, 8 more if
//! it holds a program that was filtered first, and 16 more if it is shorter than
//! could be expected), its raw length in that last case, its coded length, the
//! coded bytes and, if the other flag is set, the CRC-32C of the raw bytes. A
//! frame that does not say its size ends with a byte `0xFF`. Blocks are
//! independent, so both directions can run them on many threads. See
//! `docs/format.md` for the full layout.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod bwt;
mod cm;
mod cpu;
mod deep;
mod deepdec;
mod deepenc;
mod deepparse;
mod fast;
mod filter;
mod fixed;
mod huff;
mod lz;
mod lzdec;
mod lzenc;
mod lzp;
mod near;
mod neardec;
mod optimal;
mod parse;
mod rows;
pub mod stream;
mod suffix;
#[cfg(test)]
mod testrng;
mod varint;

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The fastest level.
pub const MIN_LEVEL: u32 = 1;
/// The level used when a level of 0 is asked for.
pub const DEFAULT_LEVEL: u32 = 3;
/// The strongest level. Levels up to 8 use the fast LZ engine. Level 9 finds
/// matches too, but predicts what it writes from what came before, which is
/// smaller and decompresses at about a third of the speed. Level 10 also sorts
/// each block (Burrows-Wheeler) and codes it with context mixing, and keeps
/// that if it is smaller. Such blocks decompress more than ten times slower
/// still.
pub const MAX_LEVEL: u32 = 10;

const MAGIC: &[u8; 3] = b"PAC";
/// The byte after the magic: the version at the top, the flags, and from bit 2
/// on how much the block log is above [`MIN_BLOCK_LOG`].
const VERSION: u8 = 3 << 6;
const FLAG_CHECKSUM: u8 = 1;
const FLAG_UNKNOWN_SIZE: u8 = 2;
const BLOCK_RAW: u8 = 0;
/// Types 1 and 2 were the first LZ and level 10 coders; they are retired and
/// refused.
const BLOCK_BWT: u8 = 3;
const BLOCK_LZ: u8 = 4;
const BLOCK_DEEP: u8 = 5;
/// Added to the type of a coded block that went through [`filter`] first.
const FILTERED: u8 = 8;
/// Added to the type of a block with a raw length of its own: it is neither as
/// long as blocks can be nor all that is left of the content.
const SHORTER: u8 = 16;
/// The level with a coder of its own between the LZ engine's and the last.
const DEEP_LEVEL: u32 = 9;
/// It does not try that coder on shorter blocks, where it hardly ever wins.
const DEEP_FROM: usize = 1 << 13;
/// The first level that looks for programs to filter. At the levels below,
/// undoing the filter would take about as long as the rest of decompression.
const FILTER_FROM: u32 = 3;
const END_MARK: u8 = 0xFF;
/// The header without the content size, and the most bytes it can take.
const HEAD: usize = 4;
const HEADER_LEN: usize = HEAD + 10;
/// The most bytes a block's type and lengths can take.
const BLOCK_HEADER_LEN: usize = 1 + 2 * 4;
const MIN_BLOCK_LOG: u32 = 16;
const MAX_BLOCK_LOG: u32 = 26;

/// Why a frame could not be decompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The input is not a valid pressa frame, or is larger than allowed.
    Corrupt,
    /// A block's bytes do not match its checksum.
    Checksum,
    /// The output buffer is too small for the frame's content.
    OutputTooSmall,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Corrupt => "pressa: corrupt input",
            Error::Checksum => "pressa: checksum mismatch",
            Error::OutputTooSmall => "pressa: output buffer too small",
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
    /// log2 of the block size, 16 to 26; 0 means the level's own: 4 MiB
    /// for levels 1 to 4, 8 MiB for 5 and 6, 64 MiB for 9, and 16 MiB for 7, 8
    /// and 10.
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

    fn threads_or_default(&self) -> usize {
        if self.threads > 0 {
            self.threads
        } else {
            std::thread::available_parallelism().map_or(1, |n| n.get())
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

fn level_or_default(level: u32) -> u32 {
    if level == 0 {
        DEFAULT_LEVEL
    } else {
        level.min(MAX_LEVEL)
    }
}

/// The largest frame that `n` input bytes can produce with any settings.
pub const fn compress_bound(n: usize) -> usize {
    // Each block stores at worst its raw bytes plus a header and checksum;
    // the smallest blocks are 64 KiB.
    HEADER_LEN + 1 + n + (n / (1 << MIN_BLOCK_LOG) + 1) * (BLOCK_HEADER_LEN + 4)
}

/// The number of bytes a frame decompresses to.
///
/// Frames from [`compress`] and [`Compressor`] store it in their header.
/// Frames written by a [`stream::Encoder`] without a pledged size do not, so
/// for those the whole frame must be given and its block headers are summed.
pub fn content_size(frame: &[u8]) -> Result<u64, Error> {
    Ok(Blocks::new(frame)?.1)
}

/// What a frame header says.
#[derive(Clone, Copy, Default)]
struct Header {
    checksum: bool,
    block_log: u32,
    /// The content size, if it is known.
    size: Option<u64>,
}

impl Header {
    /// Reads the part before the content size, and sets that to 0 if it
    /// follows.
    fn parse_head(src: &[u8; HEAD]) -> Result<Self, Error> {
        let bits = src[3] ^ VERSION;
        let block_log = MIN_BLOCK_LOG + (bits >> 2) as u32;
        if src[..3] != *MAGIC || block_log > MAX_BLOCK_LOG {
            return Err(Error::Corrupt);
        }
        Ok(Header {
            checksum: bits & FLAG_CHECKSUM != 0,
            block_log,
            size: (bits & FLAG_UNKNOWN_SIZE == 0).then_some(0),
        })
    }

    /// Reads a header and returns its length, too.
    fn parse(src: &[u8]) -> Result<(Self, usize), Error> {
        let (head, rest) = src.split_first_chunk().ok_or(Error::Corrupt)?;
        let mut h = Self::parse_head(head)?;
        let mut len = HEAD;
        if let Some(size) = &mut h.size {
            let k;
            (*size, k) = varint::get(rest).ok_or(Error::Corrupt)?;
            len += k;
        }
        Ok((h, len))
    }

    fn write(&self, dst: &mut Vec<u8>) {
        let mut bits = VERSION | ((self.block_log - MIN_BLOCK_LOG) << 2) as u8;
        if self.checksum {
            bits |= FLAG_CHECKSUM;
        }
        if self.size.is_none() {
            bits |= FLAG_UNKNOWN_SIZE;
        }
        dst.extend_from_slice(MAGIC);
        dst.push(bits);
        if let Some(size) = self.size {
            varint::put(dst, size);
        }
    }

    /// The raw length of a block that does not say so, after `done` bytes of
    /// content.
    fn block(&self, done: u64) -> usize {
        let left = self.size.map_or(u64::MAX, |s| s - done);
        left.min(1 << self.block_log) as usize
    }
}

/// How many lengths follow a block's type.
fn lengths(typ: u8) -> usize {
    (typ & SHORTER != 0) as usize + (typ & !SHORTER != BLOCK_RAW) as usize
}

/// A block's type, raw length and body length.
type BlockInfo = (u8, usize, usize);

/// Reads the start of a block, which is as long as `expected` if it does not say
/// otherwise and no longer in any case. Returns the bytes that takes, too. The
/// type must not be the end mark.
fn parse_block_header(h: &[u8], expected: usize) -> Result<(BlockInfo, usize), Error> {
    let typ = h[0] & !SHORTER;
    if typ != BLOCK_RAW && !matches!(typ & !FILTERED, BLOCK_BWT | BLOCK_LZ | BLOCK_DEEP) {
        return Err(Error::Corrupt);
    }
    let mut p = 1;
    let mut number = |max: usize| {
        let (v, k) = varint::get(&h[p..]).ok_or(Error::Corrupt)?;
        p += k;
        if v == 0 || v > max as u64 {
            return Err(Error::Corrupt);
        }
        Ok(v as usize)
    };
    let mut raw = expected;
    if h[0] & SHORTER != 0 {
        raw = number(expected)?;
    }
    // A coded body is always smaller than its block (the encoders store the
    // block raw otherwise), so no body is larger than a block may be. Checking
    // it here keeps a forged length from making a streaming reader allocate it.
    let cl = match typ {
        BLOCK_RAW => raw,
        _ => number(raw - 1)?,
    };
    Ok(((typ, raw, cl), p))
}

/// The block coder behind a level. A compressor holds one, so the unequal
/// sizes cost nothing.
#[allow(clippy::large_enum_variant)]
enum Coder {
    Near(near::Encoder),
    Lz(lzenc::Encoder),
    /// The second is for short blocks, where it may be better.
    Deep(deepenc::Encoder, lzenc::Encoder),
    /// Level 9's coders, the one that sorts, and room for a coded block while
    /// the other kind is tried.
    Best(deepenc::Encoder, lzenc::Encoder, cm::Encoder, Vec<u8>),
}

/// What level 9 makes of a block; see [`Coder::encode`].
fn encode_deep(
    e: &mut deepenc::Encoder,
    short: &mut lzenc::Encoder,
    dst: &mut Vec<u8>,
    raw: &[u8],
    mut max: usize,
) -> Option<u8> {
    // A short block teaches the model little, and the LZ engine's fixed codes
    // may do better. They also decompress several times as fast, so the model
    // has to save 1/64.
    let at = dst.len();
    let lz = raw.len() <= deepenc::SHORT && short.encode(dst, raw, max);
    if lz {
        max = dst.len() - at;
        max -= max / 64;
    }
    if raw.len() >= DEEP_FROM && e.encode(dst, at, raw, max) {
        return Some(BLOCK_DEEP);
    }
    lz.then_some(BLOCK_LZ)
}

impl Coder {
    fn new(level: u32) -> Self {
        match level {
            ..=1 => Coder::Near(near::Encoder::new()),
            2..DEEP_LEVEL => Coder::Lz(lzenc::Encoder::new(level)),
            DEEP_LEVEL => Coder::Deep(deepenc::Encoder::new(), lzenc::Encoder::new(DEEP_LEVEL - 1)),
            _ => Coder::Best(
                deepenc::Encoder::new(),
                lzenc::Encoder::new(DEEP_LEVEL - 1),
                cm::Encoder::new(),
                Vec::new(),
            ),
        }
    }

    /// The same without the code for newer CPUs, for levels that have any.
    #[cfg(test)]
    fn plain(self) -> Self {
        match self {
            Coder::Near(e) => Coder::Near(e.plain()),
            Coder::Lz(e) => Coder::Lz(e.plain()),
            Coder::Deep(e, short) => Coder::Deep(e.plain(), short.plain()),
            Coder::Best(e, short, bwt, kept) => Coder::Best(e.plain(), short.plain(), bwt, kept),
        }
    }

    /// Appends the coded form of `raw` and returns its block type, or None,
    /// leaving `dst` as it was, if that would take `max` bytes or more. `dst`
    /// never needs more spare capacity than `max`. Level 1 is never filtered,
    /// so there `max` is always the length of `raw`.
    fn encode(&mut self, dst: &mut Vec<u8>, raw: &[u8], mut max: usize) -> Option<u8> {
        match self {
            Coder::Near(e) => e.encode(dst, raw).then_some(BLOCK_LZ),
            Coder::Lz(e) => e.encode(dst, raw, max).then_some(BLOCK_LZ),
            Coder::Deep(e, short) => encode_deep(e, short, dst, raw, max),
            Coder::Best(e, short, bwt, kept) => {
                let at = dst.len();
                let typ = encode_deep(e, short, dst, raw, max);
                if typ.is_some() {
                    kept.clear();
                    kept.reserve(raw.len());
                    kept.extend_from_slice(&dst[at..]);
                    dst.truncate(at);
                    // The transform decompresses many times as slowly, so it
                    // has to save 1/64.
                    max = kept.len() - kept.len() / 64;
                }
                if bwt.encode(dst, raw, max) {
                    return Some(BLOCK_BWT);
                }
                if typ.is_some() {
                    dst.extend_from_slice(kept);
                }
                typ
            }
        }
    }
}

/// Everything a level does to a block.
struct Engine {
    filter: Option<filter::Encoder>,
    coder: Coder,
}

impl Engine {
    fn new(level: u32) -> Self {
        Engine {
            filter: (level >= FILTER_FROM).then(filter::Encoder::new),
            coder: Coder::new(level),
        }
    }

    /// Appends the coded form of `raw`, filtered first if it is a program, and
    /// returns its block type, or None if it would not shrink.
    fn encode(&mut self, dst: &mut Vec<u8>, raw: &[u8]) -> Option<u8> {
        let at = dst.len();
        if let Some(f) = &mut self.filter
            && let Some(filtered) = f.forward(raw, dst)
        {
            // What undoes the filter is in front of the coded block.
            let max = raw.len().saturating_sub(dst.len() - at);
            // The filtered block can be a bit larger than `raw`, and then too
            // large for the coders.
            if filtered.len() <= 1 << MAX_BLOCK_LOG
                && let Some(typ) = self.coder.encode(dst, filtered, max)
            {
                return Some(typ | FILTERED);
            }
            dst.truncate(at);
        }
        self.coder.encode(dst, raw, raw.len())
    }
}

/// The block size a level uses: `block_log` of 0 means its default.
fn block_log_for(level: u32, block_log: u32) -> u32 {
    let (default, max) = match level {
        ..DEEP_LEVEL => (parse::block_log(level), MAX_BLOCK_LOG),
        DEEP_LEVEL => (MAX_BLOCK_LOG, MAX_BLOCK_LOG),
        _ => (24, 24),
    };
    if block_log == 0 {
        default
    } else {
        block_log.clamp(MIN_BLOCK_LOG, max)
    }
}

/// How many raw bytes go in each block. Level 10 stops just short of 16 MiB,
/// the most its transform can index, at a multiple of 4 KiB: the filter only
/// finds tables that are aligned in their block.
fn block_size(level: u32, block_log: u32) -> usize {
    if level < MAX_LEVEL {
        1 << block_log
    } else {
        (1usize << block_log).min(bwt::MAX_BLOCK & !0xFFF)
    }
}

/// Appends one block for `raw`, which is not empty, to `dst`. Where it goes, a
/// block that does not say its length has `expected` bytes.
fn write_block(e: &mut Engine, raw: &[u8], dst: &mut Vec<u8>, checksum: bool, expected: usize) {
    let at = dst.len();
    dst.push(BLOCK_RAW);
    if raw.len() != expected {
        dst[at] = SHORTER;
        varint::put(dst, raw.len() as u64);
    }
    // The length of the body goes here. Most often it takes as many bytes as
    // that of the block.
    let head = dst.len();
    let body = head + varint::len(raw.len() as u64);
    dst.resize(body, 0);
    let typ = e.encode(dst, raw);
    let n = dst.len() - body;
    let k = varint::len(n as u64);
    match typ {
        Some(typ) if n + k < raw.len() => {
            dst[at] |= typ;
            if head + k < body {
                dst.copy_within(body.., head + k);
                dst.truncate(head + k + n);
            }
            varint::set(dst, head, n as u64);
        }
        _ => {
            dst.truncate(head);
            dst.extend_from_slice(raw);
        }
    }
    if checksum {
        dst.extend_from_slice(&crc32c::crc32c(raw).to_le_bytes());
    }
}

/// Compresses on the calling thread, reusing its tables between calls.
///
/// Once a call has run with a block size and level, later calls allocate
/// nothing, provided `dst` has [`compress_bound`] bytes of spare capacity.
pub struct Compressor {
    enc: Engine,
    level: u32,
    checksum: bool,
    block_log: u32,
}

impl Compressor {
    /// A compressor for a level from 1 to [`MAX_LEVEL`] (0 for the default),
    /// with checksums on and the level's own block size (see
    /// [`Options::block_log`]).
    pub fn new(level: u32) -> Self {
        let level = level_or_default(level);
        Compressor {
            enc: Engine::new(level),
            level,
            checksum: true,
            block_log: block_log_for(level, 0),
        }
    }

    /// Turns per-block checksums on or off.
    pub fn checksum(mut self, on: bool) -> Self {
        self.checksum = on;
        self
    }

    /// Sets the block size to `1 << log` bytes, 16 to 26; smaller blocks use
    /// less memory and suit small messages.
    pub fn block_log(mut self, log: u32) -> Self {
        self.block_log = block_log_for(self.level, log);
        self
    }

    /// Appends the frame for `src` to `dst`.
    pub fn compress_into(&mut self, src: &[u8], dst: &mut Vec<u8>) {
        let h = Header {
            checksum: self.checksum,
            block_log: self.block_log,
            size: Some(src.len() as u64),
        };
        h.write(dst);
        let mut done = 0;
        for raw in src.chunks(block_size(self.level, self.block_log)) {
            write_block(&mut self.enc, raw, dst, self.checksum, h.block(done));
            done += raw.len() as u64;
        }
    }
}

/// Decompresses on the calling thread, reusing its buffers between calls.
///
/// Once warmed up, [`decompress_to_slice`](Self::decompress_to_slice)
/// allocates nothing.
#[derive(Default)]
pub struct Decompressor {
    dec: Dec,
}

/// Per-thread decoding state.
#[derive(Default)]
struct Dec {
    coders: Coders,
    filter: filter::Decoder,
}

/// A decoder for each type of block, made when one comes by.
#[derive(Default)]
struct Coders {
    lz: Option<Box<lzdec::Decoder>>,
    deep: Option<deepdec::Decoder>,
    bwt: Option<Box<cm::Decoder>>,
}

struct BlockRef<'a> {
    typ: u8,
    raw: usize,
    body: &'a [u8],
    crc: Option<u32>,
}

/// Walks the blocks of a frame, checking every length.
#[derive(Clone, Copy)]
struct Blocks<'a> {
    src: &'a [u8],
    p: usize,
    header: Header,
    /// The raw bytes of the blocks so far.
    done: u64,
}

impl<'a> Blocks<'a> {
    /// A walker over the blocks of `src` and the frame's content size. When
    /// the header does not store the size, the block headers are summed.
    fn new(src: &'a [u8]) -> Result<(Self, u64), Error> {
        let (header, p) = Header::parse(src)?;
        let b = Blocks {
            src,
            p,
            header,
            done: 0,
        };
        let size = match header.size {
            Some(s) => s,
            None => {
                let mut walk = b;
                while walk.next_block()?.is_some() {}
                walk.done
            }
        };
        Ok((b, size))
    }

    /// The next block, or None after the last one.
    fn next_block(&mut self) -> Result<Option<BlockRef<'a>>, Error> {
        if self.header.size == Some(self.done) {
            return Ok(None);
        }
        let h = self.src.get(self.p..).unwrap_or(&[]);
        if *h.first().ok_or(Error::Corrupt)? == END_MARK && self.header.size.is_none() {
            self.p += 1;
            return Ok(None);
        }
        let expected = self.header.block(self.done);
        let ((typ, raw, cl), k) = parse_block_header(h, expected)?;
        let body = h.get(k..k + cl).ok_or(Error::Corrupt)?;
        self.p += k + cl;
        let crc = if self.header.checksum {
            let c = h.get(k + cl..k + cl + 4).ok_or(Error::Corrupt)?;
            self.p += 4;
            Some(u32::from_le_bytes(c.try_into().unwrap()))
        } else {
            None
        };
        self.done += raw as u64;
        Ok(Some(BlockRef {
            typ,
            raw,
            body,
            crc,
        }))
    }
}

impl Coders {
    /// Decodes the coded block `body` of type `typ`, filtered or not.
    fn decode(&mut self, typ: u8, body: &[u8], out: &mut [u8]) -> Result<(), Error> {
        match typ & !FILTERED {
            BLOCK_LZ => self.lz.get_or_insert_default().decode(out, body),
            BLOCK_DEEP => {
                let deep = self.deep.get_or_insert_with(deepdec::Decoder::new);
                deep.decode(out, body)
            }
            _ => {
                let bwt = (self.bwt).get_or_insert_with(|| Box::new(cm::Decoder::new()));
                bwt.decode(out, body).then_some(()).ok_or(Error::Corrupt)
            }
        }
    }
}

fn decode_block(d: &mut Dec, b: &BlockRef, out: &mut [u8]) -> Result<(), Error> {
    if b.typ == BLOCK_RAW {
        out.copy_from_slice(b.body);
    } else if b.typ & FILTERED == 0 {
        d.coders.decode(b.typ, b.body, out)?;
    } else {
        let at = d.filter.begin(b.body, b.raw)?;
        d.coders
            .decode(b.typ, &b.body[at..], d.filter.filtered(out))?;
        d.filter.inverse(out)?;
    }
    match b.crc {
        Some(c) if crc32c::crc32c(out) != c => Err(Error::Checksum),
        _ => Ok(()),
    }
}

impl Decompressor {
    /// A decompressor with empty buffers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decompresses `src` into the start of `out` and returns the number of
    /// bytes written, which is [`content_size`].
    pub fn decompress_to_slice(&mut self, src: &[u8], out: &mut [u8]) -> Result<usize, Error> {
        let (mut blocks, size) = Blocks::new(src)?;
        if size > out.len() as u64 {
            return Err(Error::OutputTooSmall);
        }
        let size = size as usize;
        let mut op = 0;
        while let Some(b) = blocks.next_block()? {
            if b.raw > size - op {
                return Err(Error::Corrupt);
            }
            decode_block(&mut self.dec, &b, &mut out[op..op + b.raw])?;
            op += b.raw;
        }
        if op != size || blocks.p != src.len() {
            return Err(Error::Corrupt);
        }
        Ok(size)
    }

    /// Appends the content of `src` to `dst`, growing it as needed. Frames
    /// above `max_output` bytes (0 for 1 GiB) are refused before anything is
    /// allocated.
    pub fn decompress_into(
        &mut self,
        src: &[u8],
        dst: &mut Vec<u8>,
        max_output: usize,
    ) -> Result<(), Error> {
        let size = content_size(src)?;
        let max = if max_output == 0 { 1 << 30 } else { max_output };
        if size > max as u64 {
            return Err(Error::Corrupt);
        }
        let base = dst.len();
        dst.resize(base + size as usize, 0);
        match self.decompress_to_slice(src, &mut dst[base..]) {
            Ok(_) => Ok(()),
            Err(e) => {
                dst.truncate(base);
                Err(e)
            }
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

/// Compresses `src` into a new frame, on several threads if `opt` allows.
pub fn compress(src: &[u8], opt: &Options) -> Vec<u8> {
    let mut dst = Vec::with_capacity(compress_bound(src.len()));
    compress_into(&mut dst, src, opt);
    dst
}

/// Appends the frame for `src` to `dst`, on several threads if `opt` allows.
pub fn compress_into(dst: &mut Vec<u8>, src: &[u8], opt: &Options) {
    let level = level_or_default(opt.level);
    let block_log = block_log_for(level, opt.block_log);
    let threads = opt.threads_or_default();
    let n_blocks = src.len().div_ceil(block_size(level, block_log));
    if threads <= 1 || n_blocks <= 1 {
        let mut c = Compressor::new(level)
            .checksum(opt.checksum)
            .block_log(block_log);
        c.compress_into(src, dst);
        return;
    }
    let h = Header {
        checksum: opt.checksum,
        block_log,
        size: Some(src.len() as u64),
    };
    h.write(dst);
    let size = block_size(level, block_log);
    let chunks: Vec<&[u8]> = src.chunks(size).collect();
    let outs: Vec<Mutex<Vec<u8>>> = chunks.iter().map(|_| Mutex::new(Vec::new())).collect();
    parallel(
        chunks.len(),
        threads,
        || Engine::new(level),
        |e, i| {
            let mut out = Vec::with_capacity(chunks[i].len() / 2);
            let expected = h.block((i * size) as u64);
            write_block(e, chunks[i], &mut out, opt.checksum, expected);
            *outs[i].lock().unwrap() = out;
        },
    );
    for o in outs {
        dst.extend_from_slice(&o.into_inner().unwrap());
    }
}

/// Decompresses a frame into a new vector, on several threads if `opt`
/// allows.
pub fn decompress(src: &[u8], opt: &Options) -> Result<Vec<u8>, Error> {
    let mut dst = Vec::new();
    decompress_into(&mut dst, src, opt)?;
    Ok(dst)
}

/// Appends the content of the frame `src` to `dst`, on several threads if
/// `opt` allows. On error, `dst` is left as it was.
pub fn decompress_into(dst: &mut Vec<u8>, src: &[u8], opt: &Options) -> Result<(), Error> {
    let threads = opt.threads_or_default();
    let max = opt.max_output_or_default();
    if threads <= 1 {
        return Decompressor::new().decompress_into(src, dst, max);
    }
    let (mut blocks, size) = Blocks::new(src)?;
    if size > max as u64 {
        return Err(Error::Corrupt);
    }
    let mut refs = Vec::new();
    let mut total = 0usize;
    while let Some(b) = blocks.next_block()? {
        total += b.raw;
        if total as u64 > size {
            return Err(Error::Corrupt);
        }
        refs.push(b);
    }
    if total as u64 != size || blocks.p != src.len() {
        return Err(Error::Corrupt);
    }
    let base = dst.len();
    dst.resize(base + total, 0);
    let mut outs: Vec<Mutex<&mut [u8]>> = Vec::with_capacity(refs.len());
    let mut rest = &mut dst[base..];
    for b in &refs {
        let (head, tail) = rest.split_at_mut(b.raw);
        outs.push(Mutex::new(head));
        rest = tail;
    }
    let errs: Vec<Mutex<Result<(), Error>>> = refs.iter().map(|_| Mutex::new(Ok(()))).collect();
    parallel(refs.len(), threads, Dec::default, |d, i| {
        let mut out = outs[i].lock().unwrap();
        *errs[i].lock().unwrap() = decode_block(d, &refs[i], &mut out);
    });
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
            Options {
                level: 10,
                block_log: 16,
                ..Options::default()
            },
        ];
        for o in &opts {
            for input in [&[][..], &[1, 2, 3][..], &src[..]] {
                let enc = compress(input, o);
                assert!(enc.len() <= compress_bound(input.len()));
                for threads in [1, 4] {
                    let mut out = b"x".to_vec();
                    decompress_into(
                        &mut out,
                        &enc,
                        &Options {
                            threads,
                            ..Options::default()
                        },
                    )
                    .unwrap();
                    assert_eq!(&out[1..], input);
                    assert_eq!(out[0], b'x');
                }
            }
        }
    }

    #[test]
    fn contexts_reuse_without_growing() {
        let src = sample();
        let mut c = Compressor::new(3).block_log(16);
        let mut d = Decompressor::new();
        let mut frame = Vec::with_capacity(compress_bound(src.len()));
        let mut out = vec![0u8; src.len()];
        for _ in 0..3 {
            frame.clear();
            let cap = frame.capacity();
            c.compress_into(&src, &mut frame);
            assert_eq!(frame.capacity(), cap);
            assert_eq!(content_size(&frame), Ok(src.len() as u64));
            assert_eq!(d.decompress_to_slice(&frame, &mut out), Ok(src.len()));
            assert_eq!(out, src);
        }
        assert_eq!(
            d.decompress_to_slice(&frame, &mut out[..10]),
            Err(Error::OutputTooSmall)
        );
    }

    /// Sixteen matches of 2^28 bytes add up to nothing in 32 bits, which must
    /// not pass for room.
    #[test]
    fn endless_matches_are_refused() {
        // Eight literals, then the matches, with offsets of 1.
        let mut lz = vec![0, 8, 0, 1, 7, 0, 0, 16, 0, 0, 16, 64];
        lz.extend([&[0][..], &[0x3C; 16], &[0], &[0xFF; 16], &[0, 0]].concat());
        // The same in a block of level 9.
        let deep = "0001000808000000000000800000000000000080000000000000008000000000\
             00000080000000000107000110000000400437809d951c569b142782ac0effd3\
             01000a01db0c0f0d00004606091a050100004000322f07140a592001490a907e\
             209e";
        let digit = |c: u8| (c as char).to_digit(16).unwrap() as u8;
        let deep: Vec<u8> = deep.bytes().map(digit).collect();
        let deep: Vec<u8> = deep.chunks(2).map(|c| c[0] << 4 | c[1]).collect();
        for (typ, mut body, shortest) in [(BLOCK_LZ, lz, 18), (BLOCK_DEEP, deep, 17)] {
            let long = (1u32 << 28) - shortest;
            body.extend([long; 16].iter().flat_map(|n| n.to_le_bytes()));
            let mut frame = Vec::new();
            let h = Header {
                checksum: false,
                block_log: 16,
                size: Some(1 << 16),
            };
            h.write(&mut frame);
            frame.push(typ);
            varint::put(&mut frame, body.len() as u64);
            frame.extend(body);
            let mut out = vec![0; 1 << 16];
            let got = Decompressor::new().decompress_to_slice(&frame, &mut out);
            assert_eq!(got, Err(Error::Corrupt));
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
    fn refuses_lz_bodies_not_smaller_than_their_block() {
        let frame = compress(&b"abcd".repeat(10_000), &Options::level(1));
        let (_, at) = Header::parse(&frame).unwrap();
        let ((typ, raw, cl), k) = parse_block_header(&frame[at..], 40_000).unwrap();
        assert_eq!((typ, raw), (BLOCK_LZ, 40_000));
        for (n, fine) in [(cl, true), (raw, false)] {
            let mut frame = [&frame[..at], &[typ], &frame[at + k..]].concat();
            let mut len = Vec::new();
            varint::put(&mut len, n as u64);
            frame.splice(at + 1..at + 1, len);
            frame.resize(frame.len() + n - cl, 0);
            assert_eq!(decompress(&frame, &Options::default()).is_ok(), fine);
        }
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

    /// No block is as long as it must not be, and one byte more is enough.
    #[test]
    fn limits_are_kept() {
        for level in 2..=MAX_LEVEL {
            let mut e = Coder::new(level);
            for (i, src) in lz::tests::corpus().iter().enumerate() {
                let src = &src[..src.len().min(40_000)];
                let mut want = b"x".to_vec();
                let typ = e.encode(&mut want, src, src.len());
                let n = want.len() - 1;
                assert_eq!(typ.is_some(), n > 0);
                if typ.is_none() {
                    continue;
                }
                let mut enc = Vec::with_capacity(n + 2);
                enc.push(b'x');
                assert_eq!(e.encode(&mut enc, src, n + 1), typ);
                assert!(enc == want, "level {level} case {i}");
                assert_eq!(enc.capacity(), n + 2, "level {level} case {i}");
                // Levels 9 and 10 may have another way to do it.
                enc.truncate(1);
                let typ = e.encode(&mut enc, src, n);
                assert!(typ.is_none() || level >= DEEP_LEVEL);
                assert!(enc.len() <= n && enc[0] == b'x', "level {level} case {i}");
                assert_eq!(enc.len() == 1, typ.is_none());
            }
        }
    }

    /// What small messages take beyond what is in them.
    #[test]
    fn small_messages() {
        let text = br#"{"id":1042,"name":"lamp","price":19.5,"tags":["home","light"],"stock":7}"#;
        for level in 2..=MAX_LEVEL {
            let opt = Options {
                checksum: false,
                ..Options::level(level)
            };
            let pack = |src: &[u8]| {
                let frame = compress(src, &opt);
                assert_eq!(decompress(&frame, &opt).unwrap(), src);
                frame.len()
            };
            assert_eq!(pack(b""), 5);
            assert_eq!(pack(b"x"), 7);
            if level < 10 {
                assert!(pack(text) < text.len(), "level {level}");
                assert!(pack(&text.repeat(3)) < text.len() + 12, "level {level}");
            }
        }
        // Frames of the first format begin with other bytes.
        assert_eq!(
            content_size(b"PACT\x02\0\x16\x01\0\0\0\0\0\0\0"),
            Err(Error::Corrupt)
        );
    }

    /// The filter needs every block to start as aligned as the first, and no
    /// coder takes more than its limit.
    #[test]
    fn blocks_start_aligned() {
        for level in MIN_LEVEL..=MAX_LEVEL {
            for log in MIN_BLOCK_LOG..=MAX_BLOCK_LOG {
                let log = block_log_for(level, log);
                let n = block_size(level, log);
                assert!(n.is_multiple_of(4096) && n <= 1 << log);
                assert!(level < MAX_LEVEL || n <= bwt::MAX_BLOCK);
            }
        }
    }

    /// Programs go through the filter before any of the coders.
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[test]
    fn programs_are_filtered() {
        let mut r = Rng::new(29);
        let all = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let src = &all[..all.len().min(1 << 20)];
        let pack = |src: &[u8], level| {
            let opt = Options {
                checksum: false,
                ..Options::level(level)
            };
            let frame = compress(src, &opt);
            (frame[Header::parse(&frame).unwrap().1], frame)
        };
        let filtered = |src: &&[u8]| pack(src, FILTER_FROM).0 & FILTERED != 0;
        let small = all.chunks(1 << 15).find(filtered).unwrap();
        for (level, coder) in [(3, BLOCK_LZ), (9, BLOCK_DEEP), (10, BLOCK_DEEP)] {
            let (typ, frame) = pack(src, level);
            assert_eq!(typ, coder | FILTERED);
            assert!(decompress(&frame, &Options::default()).unwrap() == src);
            // Damage must not panic.
            let (typ, seed) = pack(small, level);
            assert!(typ & FILTERED != 0);
            for _ in 0..if level < MAX_LEVEL { 300 } else { 30 } {
                let mut bad = seed.clone();
                for _ in 0..1 + r.below(3) {
                    // The numbers at the front matter most.
                    let far = if r.below(2) == 0 { 40 } else { bad.len() };
                    let at = HEAD + r.below((far - HEAD) as u32) as usize;
                    bad[at] = r.next() as u8;
                }
                let _ = decompress(&bad, &Options::default());
            }
        }
        // It would take the lower levels too long.
        assert_eq!(pack(src, FILTER_FROM - 1).0, BLOCK_LZ);
    }

    #[test]
    fn retired_block_type_is_refused() {
        // Level 10 sorts this. It would leave long repeats to the other coder.
        let mut r = Rng::new(3);
        let words = ["level", "ten", "sorts", "its", "blocks", "of", "words"];
        let src: Vec<u8> = (0..3000)
            .flat_map(|_| [words[r.below(7) as usize], " "].concat().into_bytes())
            .collect();
        let opt = Options {
            level: 10,
            ..Options::default()
        };
        let mut frame = compress(&src, &opt);
        let (_, at) = Header::parse(&frame).unwrap();
        assert_eq!(frame[at], BLOCK_BWT);
        assert!(decompress(&frame, &opt).unwrap() == src);
        for old in [1, 2] {
            frame[at] = old;
            assert_eq!(decompress(&frame, &opt), Err(Error::Corrupt));
        }
    }
}
