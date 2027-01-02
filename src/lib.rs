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
//! Logs get a good deal smaller with [`Options::logs`].
//!
//! When the other side has an older version of a file, the [`patch`] module stores
//! only what changed since.
//!
//! A frame is the magic `PAC`, a byte with the version, two flags and the size of
//! the largest block, the content size (unless a flag says it is unknown), and
//! then blocks. Each block is a type byte, its raw length if that is shorter than
//! could be expected, its coded length, the coded bytes and, if the other flag is
//! set, the CRC-32C of the raw bytes. The type is 0 raw, 3 bwt, 4 lz, 5 deep, 7 for
//! one that was split into columns, 36 lz or 38 mix for a short block that comes after
//! the dictionary, 8 more for a program that was filtered first, and 16 more if there
//! is a raw length. A frame that does not say its size ends with a byte `0xFF`.
//! Blocks are independent, so
//! both directions can run them on many threads, unless the frame was made with
//! [`stream::Encoder::history`]. Patches are laid out in another way. See
//! `docs/format.md` for the full layout.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod best;
mod bwt;
mod cm;
mod columns;
mod cpu;
mod deep;
mod deepdec;
mod deepenc;
mod deepparse;
mod dict;
mod fast;
mod filter;
mod fixed;
mod huff;
mod learnt;
mod linked;
mod lz;
mod lzdec;
mod lzenc;
mod lzp;
mod mix;
mod moved;
mod near;
mod neardec;
mod optimal;
mod parse;
pub mod patch;
mod rows;
pub mod stream;
mod suffix;
#[cfg(test)]
mod testrng;
mod tree;
mod varint;
mod versions;

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The fastest level.
pub const MIN_LEVEL: u32 = 1;
/// The level used when a level of 0 is asked for.
pub const DEFAULT_LEVEL: u32 = 3;
/// The strongest level. Levels up to 8 use the fast LZ engine. Level 9 finds
/// matches too, but predicts what it writes from what came before, which is
/// smaller and decompresses at about a third of the speed. Level 10 does the
/// same except where sorting the text (Burrows-Wheeler) and coding it with
/// context mixing makes it smaller. Such blocks decompress more than ten times
/// slower still.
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
const BLOCK_MIX: u8 = 6;
/// A block that [`columns`] split, which has blocks of the other types inside.
const BLOCK_COLUMNS: u8 = 7;
/// Added to the type of a coded block that went through [`filter`] first.
const FILTERED: u8 = 8;
/// Added to the type of a block with a raw length of its own: it is neither as
/// long as blocks can be nor all that is left of the content.
const SHORTER: u8 = 16;
/// Added to the type of an LZ block that may refer to the dictionary, and to that of
/// every mix block; see [`dict`].
const AFTER_DICT: u8 = 32;
/// The level with a coder of its own between the LZ engine's and the last.
const DEEP_LEVEL: u32 = 9;
/// It does not try that coder on shorter blocks, where it hardly ever wins, unless
/// they are unlike the dictionary.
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
/// How far back blocks can refer that may refer to those before them: any second
/// power of two from the first to the last.
const MIN_HISTORY_LOG: u32 = 16;
const MAX_HISTORY_LOG: u32 = 22;

/// Why a frame could not be decompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The input is not a valid pressa frame, or is larger than allowed.
    Corrupt,
    /// A block's bytes do not match its checksum.
    Checksum,
    /// The output buffer is too small for the frame's content.
    OutputTooSmall,
    /// This is a patch; see [`patch::apply`].
    NeedsOld,
    /// A patch was made for an old version of another length.
    WrongOld,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Corrupt => "pressa: corrupt input",
            Error::Checksum => "pressa: checksum mismatch",
            Error::OutputTooSmall => "pressa: output buffer too small",
            Error::NeedsOld => "pressa: this is a patch, which needs the old version",
            Error::WrongOld => "pressa: not the old version that the patch was made for",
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
    /// log2 of the block size, 16 to 26; 0 means the level's own: 4 MiB for
    /// levels 1 to 4, 8 MiB for 5, 16 MiB for 6 and 7, and 64 MiB for 8 to 10.
    pub block_log: u32,
    /// The most bytes [`decompress`] will produce; 0 means 1 GiB.
    pub max_output: usize,
    /// For logs: text with an entry on each line that looks much like others. Splits
    /// lines into columns, which makes them a good deal smaller at any level, but slower
    /// to decompress. Blocks have 32 MiB then unless `block_log` is set, and smaller
    /// ones gain less. Blocks that do not look like logs are compressed as usual.
    pub logs: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            level: 0,
            threads: 0,
            checksum: true,
            block_log: 0,
            max_output: 0,
            logs: false,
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
    /// If blocks may refer to those before them, how far back, as a power of two.
    history: Option<u32>,
    /// The content size, if it is known.
    size: Option<u64>,
}

impl Header {
    /// Reads the part before the content size, and sets that to 0 if it
    /// follows.
    fn parse_head(src: &[u8; HEAD]) -> Result<Self, Error> {
        let bits = src[3] ^ VERSION;
        if src[..3] == *MAGIC && bits & !FLAG_CHECKSUM == patch::MARK {
            return Err(Error::NeedsOld);
        }
        let mut block_log = MIN_BLOCK_LOG + (bits >> 2) as u32;
        let mut history = None;
        if block_log > MAX_BLOCK_LOG {
            history = Some(MIN_HISTORY_LOG + 2 * (block_log - MAX_BLOCK_LOG - 1));
            block_log = MIN_BLOCK_LOG;
        }
        if src[..3] != *MAGIC || history > Some(MAX_HISTORY_LOG) {
            return Err(Error::Corrupt);
        }
        Ok(Header {
            checksum: bits & FLAG_CHECKSUM != 0,
            block_log,
            history,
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
        let log = match self.history {
            Some(h) => MAX_BLOCK_LOG + 1 + (h - MIN_HISTORY_LOG) / 2,
            None => self.block_log,
        };
        let mut bits = VERSION | ((log - MIN_BLOCK_LOG) << 2) as u8;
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
/// type must not be the end mark. `linked` is whether blocks may refer to those
/// before them.
fn parse_block_header(
    h: &[u8],
    expected: usize,
    linked: bool,
) -> Result<(BlockInfo, usize), Error> {
    let typ = h[0] & !SHORTER;
    let known = match typ & !FILTERED {
        _ if linked => linked::longest(typ, 2) > 0,
        BLOCK_RAW => typ == BLOCK_RAW,
        BLOCK_COLUMNS => typ == BLOCK_COLUMNS,
        BLOCK_BWT | BLOCK_LZ | BLOCK_DEEP => true,
        _ => matches!(typ ^ AFTER_DICT, BLOCK_LZ | BLOCK_MIX),
    };
    if !known {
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
    let short = typ & AFTER_DICT != 0 && raw > dict::MOST;
    if short || typ == BLOCK_COLUMNS && raw > 1 << columns::MAX_LOG {
        return Err(Error::Corrupt);
    }
    // A coded body is always smaller than its block (the encoders store the
    // block raw otherwise), so no body is larger than a block may be. Checking
    // it here keeps a forged length from making a streaming reader allocate it.
    let cl = match typ {
        BLOCK_RAW => raw,
        _ if linked => number(linked::longest(typ, raw))?,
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
    Best(best::Best),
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
    let lz = raw.len() <= deepenc::SHORT && short.encode(dst, raw, 0, max);
    if lz {
        max = dst.len() - at;
        max -= max / 64;
    }
    if raw.len() >= DEEP_FROM && e.encode(dst, at, raw, max) {
        return Some(BLOCK_DEEP);
    }
    lz.then_some(BLOCK_LZ)
}

/// The same for what comes after the dictionary in `text`, where only the LZ engine
/// uses that. Gives up early if that needs `near` bytes or more and those are more
/// than `max`.
fn encode_deep_after(
    e: &mut deepenc::Encoder,
    short: &mut lzenc::Encoder,
    dst: &mut Vec<u8>,
    text: &[u8],
    near: usize,
    mut max: usize,
) -> Option<u8> {
    let at = dst.len();
    let raw = &text[dict::LEN..];
    let lz = short.encode(dst, text, dict::LEN, near);
    let n = dst.len() - at;
    let fits = lz && n < max;
    if lz {
        max = max.min(n - n / 64);
    } else if near > max {
        return None;
    }
    // A short block is no match for the dictionary unless it is unlike it.
    let unlike = short.borrowed() < raw.len() / 50;
    // Only the small parts for fuzzing are shorter than these blocks.
    let room = dict::MOST <= deepenc::SHORT || raw.len() <= deepenc::SHORT;
    if !room {
        dst.truncate(at);
    }
    if (raw.len() >= DEEP_FROM || unlike) && e.encode(dst, at, raw, max) {
        return Some(BLOCK_DEEP);
    }
    if !fits {
        dst.truncate(at);
    } else if !room {
        short.encode(dst, text, dict::LEN, near);
    }
    fits.then_some(BLOCK_LZ | AFTER_DICT)
}

impl Coder {
    fn new(level: u32) -> Self {
        match level {
            ..=1 => Coder::Near(near::Encoder::new()),
            2..DEEP_LEVEL => Coder::Lz(lzenc::Encoder::new(level)),
            DEEP_LEVEL => Coder::Deep(deepenc::Encoder::new(), lzenc::Encoder::new(DEEP_LEVEL - 1)),
            _ => Coder::Best(best::Best::new()),
        }
    }

    /// The same without the code for newer CPUs, for levels that have any.
    #[cfg(test)]
    fn plain(self) -> Self {
        match self {
            Coder::Near(e) => Coder::Near(e.plain()),
            Coder::Lz(e) => Coder::Lz(e.plain()),
            Coder::Deep(e, short) => Coder::Deep(e.plain(), short.plain()),
            Coder::Best(e) => Coder::Best(e.plain()),
        }
    }

    /// Whether this looks blocks of `len` bytes up in the dictionary. Level 1 does
    /// not: it is for speed above all.
    fn after_dict(&self, len: usize) -> bool {
        len <= dict::MOST && !matches!(self, Coder::Near(_))
    }

    /// The same as `encode` for what comes after the dictionary in `text`, less the last
    /// [`parse::ROOM`] bytes.
    fn encode_after(&mut self, dst: &mut Vec<u8>, text: &mut [u8], max: usize) -> Option<u8> {
        let end = text.len() - parse::ROOM;
        if let Coder::Lz(e) = self {
            let lz = e.encode_with_room(dst, text, dict::LEN..end, max);
            return lz.then_some(BLOCK_LZ | AFTER_DICT);
        }
        let text = &mut text[..end];
        match self {
            Coder::Deep(e, short) => encode_deep_after(e, short, dst, text, max, max),
            Coder::Best(e) => e.encode_after(dst, text, max),
            Coder::Near(_) | Coder::Lz(_) => None,
        }
    }

    /// Appends the coded form of `raw` and returns its block type, or None,
    /// leaving `dst` as it was, if that would take `max` bytes or more. `dst`
    /// never needs more spare capacity than `max`. Level 1 is never filtered,
    /// so there `max` is always the length of `raw`.
    fn encode(&mut self, dst: &mut Vec<u8>, raw: &[u8], max: usize) -> Option<u8> {
        match self {
            Coder::Near(e) => e.encode(dst, raw).then_some(BLOCK_LZ),
            Coder::Lz(e) => e.encode(dst, raw, 0, max).then_some(BLOCK_LZ),
            Coder::Deep(e, short) => encode_deep(e, short, dst, raw, max),
            Coder::Best(e) => e.encode(dst, raw, max),
        }
    }
}

/// Everything a level does to a block.
struct Engine {
    filter: Option<filter::Encoder>,
    coder: Coder,
    window: dict::Window,
    /// If blocks may be split into columns.
    split: Option<Box<columns::Split>>,
}

impl Engine {
    fn new(level: u32) -> Self {
        Engine {
            split: None,
            filter: (level >= FILTER_FROM).then(filter::Encoder::new),
            coder: Coder::new(level),
            window: dict::Window::default(),
        }
    }

    /// The same, and whether blocks may be split into columns.
    fn logs(mut self, on: bool) -> Self {
        self.split = on.then(|| Box::new(columns::Split::new()));
        self
    }

    /// Level 10's coder.
    fn best(&mut self) -> &mut best::Best {
        match &mut self.coder {
            Coder::Best(e) => e,
            _ => unreachable!("only for level 10"),
        }
    }

    /// Appends the coded form of `raw`, filtered first if it is a program, and
    /// returns its block type, or None if it would not shrink.
    fn encode(&mut self, dst: &mut Vec<u8>, raw: &[u8]) -> Option<u8> {
        if let Some(typ) = self.encode_filtered(dst, raw) {
            return Some(typ);
        }
        if self.coder.after_dict(raw.len()) {
            return self.encode_after(dst, raw);
        }
        self.coder.encode(dst, raw, raw.len())
    }

    /// The same for a block that is short enough for the dictionary.
    fn encode_after(&mut self, dst: &mut Vec<u8>, raw: &[u8]) -> Option<u8> {
        let text = self.window.with(raw);
        self.coder.encode_after(dst, text, raw.len())
    }

    /// The same for programs only, and None for anything else. Level 10 does not
    /// sort them.
    fn encode_filtered(&mut self, dst: &mut Vec<u8>, raw: &[u8]) -> Option<u8> {
        let at = dst.len();
        let filtered = self.filter.as_mut()?.forward(raw, dst)?;
        // What undoes the filter is in front of the coded block.
        let max = raw.len().saturating_sub(dst.len() - at);
        // The filtered block can be a bit larger than `raw`, and then too
        // large for the coders.
        let typ = match &mut self.coder {
            _ if filtered.len() > 1 << MAX_BLOCK_LOG => None,
            Coder::Best(e) => encode_deep(&mut e.deep, &mut e.short, dst, filtered, max),
            e => e.encode(dst, filtered, max),
        };
        if typ.is_none() {
            dst.truncate(at);
        }
        Some(typ? | FILTERED)
    }
}

/// The block size a level uses: `block_log` of 0 means its default, or that for `logs`.
fn block_log_for(level: u32, block_log: u32, logs: bool) -> u32 {
    match block_log {
        0 if logs => columns::MAX_LOG,
        0 if level < DEEP_LEVEL => parse::block_log(level),
        0 => MAX_BLOCK_LOG,
        log => log.clamp(MIN_BLOCK_LOG, MAX_BLOCK_LOG),
    }
}

/// Appends the blocks for `raw`, which is not empty, to `dst`. That is one, but
/// level 10 may divide it. Where the block that starts at some place in `raw`
/// goes, `expected` tells the length of one that does not say its length.
fn write_blocks(
    e: &mut Engine,
    raw: &[u8],
    dst: &mut Vec<u8>,
    checksum: bool,
    expected: impl Fn(usize) -> usize,
) {
    if let Some(mut split) = e.split.take() {
        let done = put_block(dst, raw, checksum, expected(0), |dst| {
            put_columns(e, &mut split, raw, dst)
        });
        e.split = Some(split);
        if done {
            return;
        }
    }
    if matches!(e.coder, Coder::Best(..)) {
        best::write(e, raw, dst, checksum, expected);
    } else if !put_block(dst, raw, checksum, expected(0), |dst| e.encode(dst, raw)) {
        put_raw(dst, raw, checksum, expected(0));
    }
}

/// Appends the body of a block that is split into columns, and returns its type, or None if
/// `raw` is not for that.
fn put_columns(
    e: &mut Engine,
    split: &mut columns::Split,
    raw: &[u8],
    dst: &mut Vec<u8>,
) -> Option<u8> {
    if !split.split(raw) {
        return None;
    }
    for s in &split.streams {
        varint::put(dst, s.len() as u64);
        if !s.is_empty() {
            write_blocks(e, s, dst, false, |p| s.len() - p);
        }
    }
    Some(BLOCK_COLUMNS)
}

/// Appends one block for `raw`, with what `code` appends, which returns its
/// type. Returns false, leaving `dst` as it was, if `code` returns None or the
/// block would be longer than a raw one.
fn put_block(
    dst: &mut Vec<u8>,
    raw: &[u8],
    checksum: bool,
    expected: usize,
    code: impl FnOnce(&mut Vec<u8>) -> Option<u8>,
) -> bool {
    let at = dst.len();
    put_type(dst, BLOCK_RAW, raw.len(), expected);
    // The length of the body goes here. Most often it takes as many bytes as
    // that of the block.
    let head = dst.len();
    let body = head + varint::len(raw.len() as u64);
    dst.resize(body, 0);
    let typ = code(dst);
    let n = dst.len() - body;
    let k = varint::len(n as u64);
    let Some(typ) = typ.filter(|_| n + k < raw.len()) else {
        dst.truncate(at);
        return false;
    };
    dst[at] |= typ;
    if head + k < body {
        dst.copy_within(body.., head + k);
        dst.truncate(head + k + n);
    }
    varint::set(dst, head, n as u64);
    put_checksum(dst, raw, checksum);
    true
}

/// Appends one block that holds `raw` as it is.
fn put_raw(dst: &mut Vec<u8>, raw: &[u8], checksum: bool, expected: usize) {
    put_type(dst, BLOCK_RAW, raw.len(), expected);
    dst.extend_from_slice(raw);
    put_checksum(dst, raw, checksum);
}

/// Appends the type of a block of `len` bytes and its length, if that is not
/// `expected`.
fn put_type(dst: &mut Vec<u8>, typ: u8, len: usize, expected: usize) {
    if len == expected {
        dst.push(typ);
    } else {
        dst.push(typ | SHORTER);
        varint::put(dst, len as u64);
    }
}

fn put_checksum(dst: &mut Vec<u8>, raw: &[u8], checksum: bool) {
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
    /// 0 for the default.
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
            block_log: 0,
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
        self.block_log = log;
        self
    }

    /// Turns splitting logs into columns on or off; see [`Options::logs`].
    pub fn logs(mut self, on: bool) -> Self {
        self.enc = self.enc.logs(on);
        self
    }

    /// Appends the frame for `src` to `dst`.
    pub fn compress_into(&mut self, src: &[u8], dst: &mut Vec<u8>) {
        let block_log = block_log_for(self.level, self.block_log, self.enc.split.is_some());
        let h = Header {
            checksum: self.checksum,
            block_log,
            history: None,
            size: Some(src.len() as u64),
        };
        h.write(dst);
        let mut done = 0;
        for raw in src.chunks(1 << block_log) {
            write_blocks(&mut self.enc, raw, dst, self.checksum, |p| {
                h.block(done + p as u64)
            });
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
    /// For frames whose blocks may refer to those before them, and whether this is
    /// one.
    linked: Option<linked::Decoder>,
    is_linked: bool,
    join: Option<Box<columns::Join>>,
}

impl Dec {
    /// Decodes the body of a block that was split into columns.
    fn columns(
        &mut self,
        join: &mut columns::Join,
        body: &[u8],
        out: &mut [u8],
    ) -> Result<(), Error> {
        let (mut p, mut left) = (0, out.len() as u64);
        for s in &mut join.streams {
            let (n, k) = varint::get(&body[p..]).ok_or(Error::Corrupt)?;
            // Together they are no longer than the block.
            left = left.checked_sub(n).ok_or(Error::Corrupt)?;
            s.clear();
            s.resize(n as usize, 0);
            let header = Header {
                checksum: false,
                block_log: MAX_BLOCK_LOG,
                history: None,
                size: Some(n),
            };
            let mut blocks = Blocks {
                src: body,
                p: p + k,
                header,
                done: 0,
            };
            let mut at = 0;
            while let Some(b) = blocks.next_block()? {
                if b.typ == BLOCK_COLUMNS {
                    return Err(Error::Corrupt);
                }
                decode_block(self, &b, &mut s[at..at + b.raw])?;
                at += b.raw;
            }
            p = blocks.p;
        }
        if p != body.len() {
            return Err(Error::Corrupt);
        }
        join.join(out)
    }

    /// Gets ready for a frame.
    fn start(&mut self, h: &Header) {
        self.is_linked = h.history.is_some();
        if let Some(log) = h.history {
            match &mut self.linked {
                Some(l) => l.reset(log),
                l => *l = Some(linked::Decoder::new(log)),
            }
        }
    }
}

/// A decoder for each type of block, made when one comes by.
#[derive(Default)]
struct Coders {
    lz: Option<Box<lzdec::Decoder>>,
    deep: Option<deepdec::Decoder>,
    bwt: Option<Box<cm::Decoder>>,
    mix: Option<mix::Decoder>,
    window: dict::Window,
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
        let linked = self.header.history.is_some();
        let ((typ, raw, cl), k) = parse_block_header(h, expected, linked)?;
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
        if typ & AFTER_DICT != 0 {
            let window = self.window.room(out.len());
            if typ == BLOCK_LZ | AFTER_DICT {
                let lz = self.lz.get_or_insert_default();
                lz.decode(window, dict::LEN, body)?;
            } else {
                let mix = self.mix.get_or_insert_with(mix::Decoder::new);
                mix.decode(window, body)?;
            }
            out.copy_from_slice(&window[dict::LEN..]);
            return Ok(());
        }
        match typ & !FILTERED {
            BLOCK_LZ => self.lz.get_or_insert_default().decode(out, 0, body),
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
    if let Some(l) = d.linked.as_mut().filter(|_| d.is_linked) {
        out.copy_from_slice(l.decode(b)?);
        return Ok(());
    }
    if b.typ == BLOCK_RAW {
        out.copy_from_slice(b.body);
    } else if b.typ == BLOCK_COLUMNS {
        let mut join = d
            .join
            .take()
            .unwrap_or_else(|| Box::new(columns::Join::new()));
        let done = d.columns(&mut join, b.body, out);
        d.join = Some(join);
        done?;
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
        self.dec.start(&blocks.header);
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
    let block_log = block_log_for(level, opt.block_log, opt.logs);
    let threads = opt.threads_or_default();
    let n_blocks = src.len().div_ceil(1 << block_log);
    if threads <= 1 || n_blocks <= 1 {
        let mut c = Compressor::new(level)
            .checksum(opt.checksum)
            .block_log(block_log)
            .logs(opt.logs);
        c.compress_into(src, dst);
        return;
    }
    let h = Header {
        checksum: opt.checksum,
        block_log,
        history: None,
        size: Some(src.len() as u64),
    };
    h.write(dst);
    let size = 1 << block_log;
    let chunks: Vec<&[u8]> = src.chunks(size).collect();
    let outs: Vec<Mutex<Vec<u8>>> = chunks.iter().map(|_| Mutex::new(Vec::new())).collect();
    parallel(
        chunks.len(),
        threads,
        || Engine::new(level).logs(opt.logs),
        |e, i| {
            let mut out = Vec::with_capacity(chunks[i].len() / 2);
            write_blocks(e, chunks[i], &mut out, opt.checksum, |p| {
                h.block((i * size + p) as u64)
            });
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
    if blocks.header.history.is_some() {
        // Each block needs those before it.
        return Decompressor::new().decompress_into(src, dst, max);
    }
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
    fn logs_are_split_when_asked() {
        let src = columns::tests::log(1, 400_000);
        for level in MIN_LEVEL..=MAX_LEVEL {
            let usual = Options::level(level);
            let logs = Options {
                logs: true,
                ..usual.clone()
            };
            let enc = compress(&src, &logs);
            let n = compress(&src, &usual).len();
            assert!(enc.len() < n * 9 / 10, "level {level}: {} {n}", enc.len());
            assert_eq!(decompress(&enc, &usual).unwrap(), src);
            // In parts, and with one that is no log.
            let mixed = [&src[..], &sample(), &src].concat();
            for threads in [1, 3] {
                let o = Options {
                    threads,
                    block_log: 17,
                    ..logs.clone()
                };
                let enc = compress(&mixed, &o);
                assert!(enc.len() <= compress_bound(mixed.len()));
                assert_eq!(decompress(&enc, &o).unwrap(), mixed);
            }
            for n in [0, 1, 100, 5000] {
                let enc = compress(&src[..n], &logs);
                assert_eq!(decompress(&enc, &usual).unwrap(), &src[..n]);
            }
        }
    }

    #[test]
    fn damaged_columns_do_no_harm() {
        let src = columns::tests::log(2, 30_000);
        let mut c = Compressor::new(1).checksum(false).logs(true);
        let mut enc = Vec::new();
        c.compress_into(&src, &mut enc);
        let mut d = Decompressor::new();
        let mut out = vec![0; src.len()];
        let (_, at) = Header::parse(&enc).unwrap();
        assert_eq!(enc[at], BLOCK_COLUMNS);
        for i in 0..enc.len() {
            let mut bad = enc.clone();
            bad[i] ^= 1 << (i % 8);
            let _ = d.decompress_to_slice(&bad, &mut out);
            assert!(d.decompress_to_slice(&enc[..i], &mut out).is_err());
        }
        // No block of columns has others like it inside, nor is it filtered, and so on.
        for more in [FILTERED, AFTER_DICT, FILTERED | AFTER_DICT] {
            let mut bad = enc.clone();
            bad[at] |= more;
            assert_eq!(d.decompress_to_slice(&bad, &mut out), Err(Error::Corrupt));
        }
        d.decompress_to_slice(&enc, &mut out).unwrap();
        assert!(out == src);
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
                history: None,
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
        let ((typ, raw, cl), k) = parse_block_header(&frame[at..], 40_000, false).unwrap();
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

    /// Level 10 ends blocks where the kind of data changes, and stays within the
    /// bound.
    #[test]
    fn level_10_divides() {
        let mut r = Rng::new(31);
        let mib = 1 << (20 - lz::SMALLER);
        // What a letter is depends on the two before.
        let mut src = vec![b' '; 2];
        while src.len() < 4 * mib {
            let n = src.len();
            let c = src[n - 2] as u32 * 11 + src[n - 1] as u32 * 37 + r.below(3);
            src.push(b' ' + (c % 64) as u8);
        }
        while src.len() < 7 * mib {
            let at = src.len() - 3 * (5 + r.below(9000) as usize);
            src.extend_from_within(at..at + 5 + r.below(9) as usize);
            src.push(r.next() as u8);
        }
        let (text, mixed) = (0..4 * mib, 4 * mib..7 * mib);
        src.extend((0..mib).map(|_| r.next() as u8));
        src.extend_from_within(mixed);
        src.extend_from_within(text);
        for threads in [1, 2] {
            let opt = Options {
                threads,
                ..Options::level(10)
            };
            let mut frame = Vec::with_capacity(compress_bound(src.len()));
            let p = frame.as_ptr();
            compress_into(&mut frame, &src, &opt);
            assert_eq!(p, frame.as_ptr(), "it grew");
            let mut types = Vec::new();
            let mut blocks = Blocks::new(&frame).unwrap().0;
            while let Some(b) = blocks.next_block().unwrap() {
                types.push(b.typ);
            }
            assert!(types.len() > 2, "{types:?}");
            assert!(
                types.contains(&BLOCK_BWT) && types.contains(&BLOCK_DEEP),
                "{types:?}"
            );
            assert!(decompress(&frame, &opt).unwrap() == src);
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

    /// Blocks of all sizes and kinds up to what may come after the dictionary.
    fn short_blocks(r: &mut Rng) -> Vec<Vec<u8>> {
        let text = dict::text();
        let program = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let sizes = [
            1, 2, 7, 8, 40, 63, 64, 65, 130, 500, 1000, 4096, 9000, 20_000,
        ];
        let sizes = sizes
            .into_iter()
            .chain([40_000, dict::MOST - 1, dict::MOST]);
        let mut all = Vec::new();
        for (k, n) in sizes.enumerate() {
            // Parts of the dictionary, of what came before, and noise.
            let mut mixed = Vec::new();
            while mixed.len() < n {
                let m = 1 + r.below(200) as usize;
                let at = r.below((text.len() - m) as u32) as usize;
                match r.below(4) {
                    0 => mixed.extend((0..m / 4).map(|_| r.next() as u8)),
                    1 if at < mixed.len() => {
                        let end = mixed.len().min(at + m);
                        mixed.extend_from_within(at..end);
                    }
                    _ => mixed.extend_from_slice(&text[at..at + m]),
                }
            }
            mixed.truncate(n);
            all.push(mixed);
            // Numbers that grow.
            let waves =
                (0..n).map(|i| ((i / 2 * (3 + i % 2)) >> (i % 2 * 8)) as u8 ^ r.below(4) as u8);
            all.push(waves.collect());
            if n > 10_000 && k % 2 == 0 {
                continue;
            }
            let few = 2 + k as u32 % 7;
            all.push((0..n).map(|_| b'a' + r.below(few) as u8).collect());
            let at = r.below((program.len() - n) as u32) as usize;
            all.push(program[at..at + n].to_vec());
            all.push(text[text.len().saturating_sub(n)..].to_vec());
            if n < 10_000 {
                all.push((0..n).map(|_| r.next() as u8).collect());
                all.push(vec![b'-'; n]);
            }
        }
        all
    }

    impl Coders {
        /// The same without the code for newer CPUs.
        fn plain() -> Self {
            Coders {
                lz: Some(Box::new(lzdec::Decoder::default().plain())),
                deep: Some(deepdec::Decoder::new().plain()),
                mix: Some(mix::Decoder::new().plain()),
                ..Coders::default()
            }
        }
    }

    #[test]
    fn short_blocks_round_trip() {
        let mut r = Rng::new(41);
        let blocks = short_blocks(&mut r);
        let mut decoders = [Coders::default(), Coders::plain()];
        let mut seen = [0; 64];
        for level in 2..=MAX_LEVEL {
            let mut coders = [Coder::new(level), Coder::new(level).plain()];
            let mut window = dict::Window::default();
            for (i, src) in blocks.iter().enumerate() {
                let what = format!("level {level} block {i} of {}", src.len());
                let [(typ, enc), same] = coders.each_mut().map(|c| {
                    // No more room than raw bytes take: nobody may ask for it.
                    let mut enc = Vec::with_capacity(src.len() + 1);
                    enc.push(b'x');
                    let at = enc.as_ptr();
                    let typ = c.encode_after(&mut enc, window.with(src), src.len());
                    assert_eq!(enc.as_ptr(), at, "{what}");
                    assert_eq!(enc.len() > 1, typ.is_some(), "{what}");
                    assert!(enc.len() <= src.len().max(1), "{what}");
                    (typ, enc.split_off(1))
                });
                assert!((typ, &enc) == (same.0, &same.1), "{what}");
                let Some(typ) = typ else { continue };
                seen[typ as usize] += 1;
                for d in &mut decoders {
                    let mut out = vec![0; src.len() + 1];
                    let n = src.len();
                    d.decode(typ, &enc, &mut out[..n]).expect(&what);
                    assert!(out[..n] == **src, "{what}");
                    assert!(d.decode(typ, &enc, &mut out[1..n]).is_err(), "{what}");
                    let cut = &enc[..enc.len() - 1];
                    assert!(d.decode(typ, cut, &mut out[..n]).is_err(), "{what}");
                    if n < dict::MOST {
                        assert!(d.decode(typ, &enc, &mut out).is_err(), "{what}");
                    }
                }
                // Damage must not panic, and do the same to both.
                let mut bad = enc.to_vec();
                for _ in 0..if src.len() < 5000 { 8 } else { 1 } {
                    let most = if r.below(2) == 0 { 20 } else { bad.len() };
                    let at = r.below(most.min(bad.len()) as u32) as usize;
                    bad[at] = r.next() as u8;
                    let mut outs = [(); 2].map(|_| vec![0; src.len()]);
                    let [a, b] = &mut outs;
                    let ok = decoders[0].decode(typ, &bad, a);
                    assert_eq!(decoders[1].decode(typ, &bad, b), ok, "{what}");
                    assert!(ok.is_err() || a == b, "{what}");
                }
            }
        }
        for typ in [
            BLOCK_LZ | AFTER_DICT,
            BLOCK_MIX | AFTER_DICT,
            BLOCK_DEEP,
            BLOCK_BWT,
        ] {
            assert!(seen[typ as usize] > 3, "type {typ}: {seen:?}");
        }
    }

    #[test]
    fn only_some_blocks_follow_the_dictionary() {
        let header = |typ: u8, raw: usize| parse_block_header(&[typ, 5, 0, 0, 0, 0], raw, false);
        for typ in [BLOCK_LZ | AFTER_DICT, BLOCK_MIX | AFTER_DICT] {
            assert!(header(typ, dict::MOST).is_ok());
            assert!(header(typ, dict::MOST + 1).is_err());
            assert!(header(typ | FILTERED, dict::MOST).is_err());
        }
        for typ in [BLOCK_MIX, BLOCK_MIX | FILTERED] {
            assert!(header(typ, 100).is_err());
        }
        for typ in [BLOCK_RAW, BLOCK_BWT, BLOCK_DEEP] {
            assert!(header(typ | AFTER_DICT, 100).is_err());
        }
    }

    /// Frames must stay readable, so the dictionary can never change.
    #[test]
    fn the_dictionary_is_what_it_was() {
        assert_eq!(dict::text().len(), dict::LEN);
        assert_eq!(crc32c::crc32c(dict::text()), 3_949_982_435);
        // And these do with what is known from it.
        let text = r#"{"id": 7, "name": "pressa", "created_at": "2027-01-02T10:14:59Z"}"#;
        let frames = [
            "504143dd412434043b01032c31d8162020efd3799c6ea5c3d93acee6d1e17430\
             f7b03d3ffa7b7e0e31d7b0a9f56712730ffb715ecc350f0fcc3f7e5d79b2fc",
            "504143e9412624fefe5805c0acce7a06ad0399e9755fe54aeeb0b9ed5b0a87cf\
             759c274351b35c45c94b875d79b2fc",
        ];
        for frame in frames {
            let digits: Vec<_> = frame
                .chars()
                .map(|c| c.to_digit(16).unwrap() as u8)
                .collect();
            let frame: Vec<_> = digits.chunks(2).map(|c| c[0] << 4 | c[1]).collect();
            let back = decompress(&frame, &Options::default()).unwrap();
            assert!(back == text.as_bytes());
        }
    }
}
