//! Stores a new version of a file as what changed since an old one.
//!
//! ```
//! let old = b"one version of a file, with much that stays\n".repeat(100);
//! let mut new = old.clone();
//! new.splice(2000..2010, *b"something else");
//!
//! let patch = pressa::patch::make(&old, &new, 9);
//! assert!(patch.len() < 80);
//! assert_eq!(pressa::patch::apply(&old, &patch).unwrap(), new);
//! ```
//!
//! Both sides need the whole old version, byte for byte as it was, and hold both
//! versions in memory. A patch remembers how long the old one was, and a
//! checksum of the new one, so applying it to another file is an error.
//!
//! For repeated work without allocation, keep an [`Encoder`] and a [`Decoder`].

use crate::moved::{Moved, Side};
use crate::versions::{Copied, Finder, SHORTEST};
use crate::{
    BLOCK_COLUMNS, BlockRef, Dec, Engine, Error, FILTERED, FLAG_CHECKSUM, HEAD, MAGIC,
    MAX_HISTORY_LOG, MIN_HISTORY_LOG, VERSION, block_log_for, decode_block, level_or_default,
    linked, parse_block_header, varint, write_blocks,
};
use std::ops::Range;

/// What takes the place of the block size in the header.
pub(crate) const MARK: u8 = 15 << 2;
/// In the second byte of flags: addresses are predicted, and new bytes are in blocks
/// that follow each other and parts of the old version, some of which may be mix blocks.
const FLAG_MOVED: u8 = 1;
const FLAG_AFTER: u8 = 2;
const FLAG_MIX: u8 = 4;
/// The longest block of a list, and the largest log2 for blocks of new bytes, and what
/// that is at least.
const LIST_BLOCK: usize = 1 << 22;
const MAX_LOG: u32 = 24;
const MIN_LOG: u32 = 16;
/// How many bytes of the old version are of use on both sides of what was replaced, and
/// how many new ones there have to be.
const AROUND: usize = 128;
const WORTH: usize = 8;
/// How many bytes of the old version there are at most for each of a block.
const MOST_BEFORE: usize = 16;
/// The most new bytes of a program that levels 9 and 10 pack both ways.
const BOTH_UP_TO: usize = 1 << 18;
/// The most new bytes that levels 9 and 10 use the model of mix blocks for, which is slow.
const MIX_UP_TO: [usize; 2] = [1 << 16, 1 << 22];

/// Compresses `new` so that it takes `old` to get it back. Levels are those of
/// [`compress`](crate::compress).
pub fn make(old: &[u8], new: &[u8], level: u32) -> Vec<u8> {
    let mut dst = Vec::new();
    Encoder::new(level).encode_into(old, new, &mut dst);
    dst
}

/// What [`make`] was given as `new`, for the same `old`. Refuses to make more than
/// 1 GiB; see [`Decoder::decode_into`] for more.
pub fn apply(old: &[u8], patch: &[u8]) -> Result<Vec<u8>, Error> {
    let mut dst = Vec::new();
    Decoder::new().decode_into(old, patch, &mut dst, 0)?;
    Ok(dst)
}

/// The length of the new version, for a patch.
pub fn content_size(patch: &[u8]) -> Result<u64, Error> {
    Ok(Header::parse(patch)?.0.size)
}

/// Whether this starts like a patch, and not like a frame that needs no old version.
pub fn is_patch(frame: &[u8]) -> bool {
    Header::parse(frame).is_ok()
}

struct Header {
    checksum: bool,
    size: u64,
    old: u64,
    moved: bool,
    after: bool,
    mix: bool,
    /// log2 of the longest block of new bytes, or how far back they may refer.
    log: u32,
}

impl Header {
    fn write(&self, dst: &mut Vec<u8>) {
        dst.extend_from_slice(MAGIC);
        dst.push(VERSION | MARK | if self.checksum { FLAG_CHECKSUM } else { 0 });
        varint::put(dst, self.size);
        varint::put(dst, self.old);
        let flag = |on: bool, flag: u8| if on { flag } else { 0 };
        dst.push(
            ((self.log - MIN_LOG) << 3) as u8
                | flag(self.moved, FLAG_MOVED)
                | flag(self.after, FLAG_AFTER)
                | flag(self.mix, FLAG_MIX),
        );
    }

    /// Which of [`Encoder::packed`] this is for.
    fn kind(&self) -> usize {
        self.after as usize + self.mix as usize
    }

    /// Returns its length, too.
    fn parse(src: &[u8]) -> Result<(Self, usize), Error> {
        let (head, rest) = src.split_first_chunk::<HEAD>().ok_or(Error::Corrupt)?;
        if head[..3] != *MAGIC || head[3] & !FLAG_CHECKSUM != VERSION | MARK {
            return Err(Error::Corrupt);
        }
        let (size, a) = varint::get(rest).ok_or(Error::Corrupt)?;
        let (old, b) = varint::get(&rest[a..]).ok_or(Error::Corrupt)?;
        let flags = *rest.get(a + b).ok_or(Error::Corrupt)?;
        let log = MIN_LOG + (flags >> 3) as u32;
        let after = flags & FLAG_AFTER != 0;
        if log > if after { MAX_HISTORY_LOG } else { MAX_LOG } {
            return Err(Error::Corrupt);
        }
        let h = Header {
            checksum: head[3] & FLAG_CHECKSUM != 0,
            size,
            old,
            moved: flags & FLAG_MOVED != 0,
            after,
            mix: flags & FLAG_MIX != 0,
            log,
        };
        Ok((h, HEAD + a + b + 1))
    }
}

/// Goes through the bytes that are not copied, in blocks.
struct Rest<'a> {
    copies: &'a [Copied],
    old: usize,
    /// The gap between copies that comes next, where the old version goes on, and how much
    /// of it is over.
    gap: usize,
    at: usize,
    from: usize,
    done: usize,
    size: usize,
}

impl<'a> Rest<'a> {
    fn new(copies: &'a [Copied], old: usize, size: usize) -> Self {
        Rest {
            copies,
            old,
            gap: 0,
            at: 0,
            from: 0,
            done: 0,
            size,
        }
    }

    /// Finds where the next block goes, which has `n` bytes, and the parts of the old
    /// version that come before it.
    fn block(&mut self, n: usize, parts: &mut Vec<Range<usize>>, before: &mut Vec<Range<usize>>) {
        parts.clear();
        before.clear();
        let (mut left, mut room) = (n, n * MOST_BEFORE);
        while left > 0 {
            let next = self.copies.get(self.gap);
            let end = next.map_or(self.size, |c| c.new);
            let len = end - self.at;
            if self.done == 0 && len >= WORTH && room > 0 {
                let to = next.map_or(self.old, |c| c.old);
                // What these bytes replaced, unless they come from somewhere else.
                let was = match to.checked_sub(self.from) {
                    Some(n) if n > 0 => n.min(4 * len + 1024),
                    _ => len + len / 2,
                };
                let from = self.from.saturating_sub(AROUND);
                let to = (self.from + was + AROUND).min(self.old);
                let to = to.min(from + room);
                if from < to {
                    room -= to - from;
                    before.push(from..to);
                }
            }
            let take = (len - self.done).min(left);
            if take > 0 {
                let at = self.at + self.done;
                parts.push(at..at + take);
                self.done += take;
                left -= take;
            }
            if self.done == len {
                self.done = 0;
                self.gap += 1;
                if let Some(c) = next {
                    (self.at, self.from) = (c.new + c.len, c.old + c.len);
                }
            }
        }
    }
}

/// The bytes in copies that are not as expected: how many are, how many are not, and so
/// on, and what has to be added to those.
#[derive(Default)]
struct Edits {
    runs: Vec<u8>,
    values: Vec<u8>,
    count: usize,
    same: usize,
    other: usize,
}

impl Edits {
    fn clear(&mut self) {
        self.runs.clear();
        self.values.clear();
        (self.count, self.same, self.other) = (0, 0, 0);
    }

    fn finish(&mut self) {
        if self.other > 0 {
            varint::put(&mut self.runs, self.same as u64);
            varint::put(&mut self.runs, self.other as u64 - 1);
            self.count += 1;
            (self.same, self.other) = (0, 0);
        }
    }

    #[inline(always)]
    fn same(&mut self, n: usize) {
        if n > 0 {
            self.finish();
            self.same += n;
        }
    }

    #[inline(always)]
    fn note(&mut self, is: u8, was: u8) {
        if is == was {
            self.same(1);
        } else {
            self.other += 1;
            self.values.push(is.wrapping_sub(was));
        }
    }

    fn len(&self) -> usize {
        self.runs.len() + self.values.len()
    }
}

/// Writes down where the walk over the copies goes wrong.
struct Compare<'a> {
    old: &'a [u8],
    new: &'a [u8],
    edits: &'a mut Edits,
}

impl Side for Compare<'_> {
    #[inline(always)]
    fn copy(&mut self, at: usize, from: usize, n: usize) {
        let (is, was) = (&self.new[at..at + n], &self.old[from..from + n]);
        let (a, x) = is.as_chunks::<16>();
        let (b, y) = was.as_chunks::<16>();
        for (a, b) in a.iter().zip(b) {
            if a == b {
                self.edits.same(16);
            } else {
                a.iter().zip(b).for_each(|(&a, &b)| self.edits.note(a, b));
            }
        }
        x.iter().zip(y).for_each(|(&a, &b)| self.edits.note(a, b));
    }

    #[inline(always)]
    fn field(&mut self, at: usize, guess: u32) -> u32 {
        let is = self.right(at);
        if is == guess {
            self.edits.same(4);
        } else {
            let pairs = is.to_le_bytes().into_iter().zip(guess.to_le_bytes());
            pairs.for_each(|(a, b)| self.edits.note(a, b));
        }
        is
    }

    #[inline(always)]
    fn right(&self, at: usize) -> u32 {
        u32::from_le_bytes(*self.new[at..].first_chunk().unwrap())
    }
}

/// Makes patches, reusing its tables between calls.
///
/// Once it has made one, later ones for versions that are as long and as different
/// allocate nothing if `dst` has room.
pub struct Encoder {
    level: u32,
    checksum: bool,
    engine: Engine,
    finder: Finder,
    moved: Option<Box<Moved>>,
    edits: [Edits; 2],
    list: Vec<u8>,
    text: Vec<u8>,
    scratch: Vec<u8>,
    /// The new bytes, in blocks of their own, and in ones that follow each other, without
    /// mix blocks and with them.
    packed: [Vec<u8>; 3],
    linked: [Option<linked::Encoder>; 2],
    parts: Vec<Range<usize>>,
    before: Vec<Range<usize>>,
}

impl Encoder {
    /// An encoder for a level from 1 to [`MAX_LEVEL`](crate::MAX_LEVEL) (0 for the
    /// default), with a checksum.
    pub fn new(level: u32) -> Self {
        let level = level_or_default(level);
        Encoder {
            level,
            checksum: true,
            // Patches are small, so the first level's coder would save no time.
            engine: Engine::new(level.max(2)),
            finder: Finder::new(),
            moved: None,
            edits: Default::default(),
            list: Vec::new(),
            text: Vec::new(),
            scratch: Vec::new(),
            packed: Default::default(),
            linked: [None, None],
            parts: Vec::new(),
            before: Vec::new(),
        }
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    fn plain(mut self) -> Self {
        self.finder = self.finder.plain();
        self.moved = Some(Box::new(Moved::new().plain()));
        for (e, level) in self.linked.iter_mut().zip([self.level.clamp(2, 9), 10]) {
            *e = Some(linked::Encoder::new(level, MIN_HISTORY_LOG).plain());
        }
        self
    }

    /// Turns the checksum on or off. Without it, nothing notices an old version that is
    /// as long as the right one but not the same.
    pub fn checksum(mut self, on: bool) -> Self {
        self.checksum = on;
        self
    }

    /// Appends the patch that makes `new` out of `old` to `dst`.
    pub fn encode_into(&mut self, old: &[u8], new: &[u8], dst: &mut Vec<u8>) {
        self.finder.find(old, new);
        let copies = &self.finder.copies;
        let [edits, others] = &mut self.edits;
        edits.clear();
        let mut side = Compare { old, new, edits };
        for c in copies {
            side.copy(c.new, c.old, c.len);
        }
        edits.finish();
        let mut moved = false;
        // Programs have many edits, and it would take time in vain for all else.
        if self.level > 1 && edits.values.len() > 16 + new.len() / 1024 {
            let m = self.moved.get_or_insert_with(|| Box::new(Moved::new()));
            others.clear();
            let edits_moved = &mut *others;
            let mut side = Compare {
                old,
                new,
                edits: edits_moved,
            };
            m.walk(old, copies, &mut side);
            others.finish();
            moved = others.len() < edits.len();
        }
        let h = self.pack(old, new, moved);
        h.write(dst);

        let copies = &self.finder.copies;
        varint::put(dst, copies.len() as u64);
        self.list.clear();
        let mut at = 0;
        for c in copies {
            varint::put(&mut self.list, (c.new - at) as u64);
            at = c.new + c.len;
        }
        for c in copies {
            varint::put(&mut self.list, (c.len - SHORTEST) as u64);
        }
        let mut at = 0;
        for c in copies {
            let by = c.old as i64 - at;
            varint::put(&mut self.list, ((by << 1) ^ (by >> 63)) as u64);
            at = (c.old + c.len) as i64;
        }
        put_list(&mut self.engine, &self.list, dst);
        let edits = &self.edits[moved as usize];
        varint::put(dst, edits.count as u64);
        put_list(&mut self.engine, &edits.runs, dst);
        put_list(&mut self.engine, &edits.values, dst);
        dst.extend_from_slice(&self.packed[h.kind()]);
        if self.checksum {
            dst.extend_from_slice(&crc32c::crc32c(new).to_le_bytes());
        }
    }

    /// Compresses the bytes that are in no copy into `self.packed`, and returns the header
    /// that says how.
    fn pack(&mut self, old: &[u8], new: &[u8], moved: bool) -> Header {
        let mut h = Header {
            checksum: self.checksum,
            size: new.len() as u64,
            old: old.len() as u64,
            moved,
            after: false,
            mix: false,
            log: block_log_for(self.level, 0, false).min(MAX_LOG),
        };
        let size = new.len() - self.finder.copies.iter().map(|c| c.len).sum::<usize>();
        // Programs are better off filtered, unless there is too little to learn from. The
        // last levels find out.
        let program = self.pack_apart(new, size, h.log);
        if !program || (self.level >= 9 && size <= BOTH_UP_TO) {
            let mut log = MIN_HISTORY_LOG;
            while log < MAX_HISTORY_LOG && size > 1 << (log - 2) {
                log += 2;
            }
            let mix = self.level >= 9 && size <= MIX_UP_TO[self.level as usize - 9];
            for mix in &[false, true][..1 + mix as usize] {
                self.pack_after(old, new, size, *mix, log);
                // Below level 9, the other way was not finished.
                let only = self.level < 9 && !h.after;
                if only || self.packed[1 + *mix as usize].len() < self.packed[h.kind()].len() {
                    (h.after, h.mix, h.log) = (true, *mix, log);
                }
            }
        }
        h
    }

    /// Puts blocks of their own for the `left` new bytes in `self.packed[0]`. Returns
    /// whether they are from a program. Below level 9, stops if they are not.
    fn pack_apart(&mut self, new: &[u8], mut left: usize, log: u32) -> bool {
        let dst = &mut self.packed[0];
        dst.clear();
        let mut program = false;
        if self.level < 3 {
            return false;
        }
        let mut rest = Rest::new(&self.finder.copies, 0, new.len());
        while left > 0 {
            let n = left.min(1 << log);
            rest.block(n, &mut self.parts, &mut self.before);
            self.text.clear();
            for p in &self.parts {
                self.text.extend_from_slice(&new[p.clone()]);
            }
            let first = dst.is_empty();
            write_blocks(&mut self.engine, &self.text, dst, false, |p| n - p);
            if first {
                program = dst[0] & FILTERED != 0;
                if !program && self.level < 9 {
                    return false;
                }
            }
            left -= n;
        }
        program
    }

    /// Puts blocks that follow each other, and what was there in the old version, in
    /// `self.packed`.
    fn pack_after(&mut self, old: &[u8], new: &[u8], mut left: usize, mix: bool, log: u32) {
        let level = if mix { 10 } else { self.level.clamp(2, 9) };
        let e = self.linked[mix as usize].get_or_insert_with(|| linked::Encoder::new(level, log));
        e.reset_to(log);
        let dst = &mut self.packed[1 + mix as usize];
        dst.clear();
        let mut rest = Rest::new(&self.finder.copies, old.len(), new.len());
        while left > 0 {
            let n = left.min(linked::MOST);
            rest.block(n, &mut self.parts, &mut self.before);
            self.text.clear();
            for b in &self.before {
                self.text.extend_from_slice(&old[b.clone()]);
            }
            e.learn(&self.text, &mut self.scratch);
            for p in &self.parts {
                e.add(&new[p.clone()]);
            }
            e.put(dst, false, n);
            left -= n;
        }
    }
}

/// Appends the length of a list and blocks for it.
fn put_list(e: &mut Engine, list: &[u8], dst: &mut Vec<u8>) {
    varint::put(dst, list.len() as u64);
    let mut left = list.len();
    for raw in list.chunks(LIST_BLOCK) {
        write_blocks(e, raw, dst, false, |p| (left - p).min(LIST_BLOCK));
        left -= raw.len();
    }
}

/// Reads what [`put_list`] wrote at the start of `src` and returns what is after it.
fn get_list<'a>(
    d: &mut Dec,
    src: &'a [u8],
    most: usize,
    list: &mut Vec<u8>,
) -> Result<&'a [u8], Error> {
    let (n, mut src) = number(src, most)?;
    list.clear();
    while list.len() < n {
        let at = list.len();
        let left = (n - at).min(LIST_BLOCK);
        let b;
        (b, src) = block(src, left, false)?;
        list.resize(at + b.raw, 0);
        decode_block(d, &b, &mut list[at..])?;
    }
    Ok(src)
}

/// The number at the start of `src`, if it is no more than `most`, and what is after it.
fn number(src: &[u8], most: usize) -> Result<(usize, &[u8]), Error> {
    let (v, k) = varint::get(src).ok_or(Error::Corrupt)?;
    if v > most as u64 {
        return Err(Error::Corrupt);
    }
    Ok((v as usize, &src[k..]))
}

/// The block at the start of `src`, and what is after it.
fn block(src: &[u8], expected: usize, linked: bool) -> Result<(BlockRef<'_>, &[u8]), Error> {
    src.first().ok_or(Error::Corrupt)?;
    let ((typ, raw, n), k) = parse_block_header(src, expected, linked)?;
    if typ == BLOCK_COLUMNS {
        return Err(Error::Corrupt);
    }
    let (body, rest) = src[k..].split_at_checked(n).ok_or(Error::Corrupt)?;
    let crc = None;
    Ok((
        BlockRef {
            typ,
            raw,
            body,
            crc,
        },
        rest,
    ))
}

/// Makes the copies right where the walk goes wrong.
struct Correct<'a> {
    old: &'a [u8],
    out: &'a mut [u8],
    runs: &'a [u8],
    values: &'a [u8],
    left: usize,
    /// How many bytes are right before the next that are not, and how many those are.
    same: usize,
    other: usize,
    bad: bool,
}

impl Correct<'_> {
    fn next(&mut self) {
        if self.left == 0 {
            // No copies are this long.
            (self.same, self.other) = (usize::MAX, 0);
            return;
        }
        self.left -= 1;
        let mut number = || match number(self.runs, usize::MAX / 2) {
            Ok((v, rest)) => {
                self.runs = rest;
                v
            }
            Err(_) => {
                (self.left, self.bad) = (0, true);
                usize::MAX / 2
            }
        };
        (self.same, self.other) = (number(), number() + 1);
        if self.other > self.values.len() {
            (self.left, self.bad) = (0, true);
            (self.same, self.other) = (usize::MAX, 0);
        }
    }

    #[inline(always)]
    fn fix(&mut self, mut at: usize, n: usize) {
        let end = at + n;
        while self.same < end - at {
            at += self.same;
            let n = self.other.min(end - at);
            let (values, rest) = self.values.split_at(n);
            for (b, v) in self.out[at..at + n].iter_mut().zip(values) {
                *b = b.wrapping_add(*v);
            }
            self.values = rest;
            (self.same, self.other) = (0, self.other - n);
            at += n;
            if self.other == 0 {
                self.next();
            }
        }
        self.same -= end - at;
    }
}

impl Side for Correct<'_> {
    #[inline(always)]
    fn copy(&mut self, at: usize, from: usize, n: usize) {
        let (to, from) = (&mut self.out[at..at + n], &self.old[from..from + n]);
        // Most are short.
        if n < 16 {
            to.iter_mut().zip(from).for_each(|(a, b)| *a = *b);
        } else {
            to.copy_from_slice(from);
        }
        self.fix(at, n);
    }

    #[inline(always)]
    fn field(&mut self, at: usize, guess: u32) -> u32 {
        self.out[at..at + 4].copy_from_slice(&guess.to_le_bytes());
        self.fix(at, 4);
        self.right(at)
    }

    #[inline(always)]
    fn right(&self, at: usize) -> u32 {
        u32::from_le_bytes(*self.out[at..].first_chunk().unwrap())
    }
}

/// Applies patches, reusing its buffers between calls.
///
/// Once warmed up, [`decode_to_slice`](Self::decode_to_slice) allocates nothing.
#[derive(Default)]
pub struct Decoder {
    dec: Dec,
    moved: Option<Box<Moved>>,
    copies: Vec<Copied>,
    /// The copies, and the runs and values of the edits.
    lists: [Vec<u8>; 3],
    text: Vec<u8>,
    parts: Vec<Range<usize>>,
    before: Vec<Range<usize>>,
}

impl Decoder {
    /// A decoder with empty buffers.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    fn plain(mut self) -> Self {
        self.moved = Some(Box::new(Moved::new().plain()));
        self.dec.linked = Some(linked::Decoder::new(MIN_HISTORY_LOG).plain());
        self
    }

    /// Appends the new version to `dst`. Refuses to make more than `max_output` bytes (0
    /// for 1 GiB) before anything is allocated. On error, `dst` is left as it was.
    pub fn decode_into(
        &mut self,
        old: &[u8],
        patch: &[u8],
        dst: &mut Vec<u8>,
        max_output: usize,
    ) -> Result<(), Error> {
        let max = if max_output == 0 { 1 << 30 } else { max_output };
        let (Header { size, old: n, .. }, _) = Header::parse(patch)?;
        if n != old.len() as u64 {
            return Err(Error::WrongOld);
        }
        if size > max as u64 {
            return Err(Error::Corrupt);
        }
        let base = dst.len();
        dst.resize(base + size as usize, 0);
        let done = self.decode_to_slice(old, patch, &mut dst[base..]);
        if done.is_err() {
            dst.truncate(base);
        }
        done.map(|_| ())
    }

    /// Writes the new version to the start of `out` and returns its length, which is
    /// [`content_size`].
    pub fn decode_to_slice(
        &mut self,
        old: &[u8],
        patch: &[u8],
        out: &mut [u8],
    ) -> Result<usize, Error> {
        let (h, at) = Header::parse(patch)?;
        if h.old != old.len() as u64 {
            return Err(Error::WrongOld);
        }
        if h.size > out.len() as u64 {
            return Err(Error::OutputTooSmall);
        }
        let out = &mut out[..h.size as usize];
        let mut src = &patch[at..];
        // No list is longer than this, whatever the encoder does.
        let most = out.len() + 64;
        self.dec.is_linked = false;

        let n;
        (n, src) = number(src, out.len() / SHORTEST)?;
        src = get_list(&mut self.dec, src, most, &mut self.lists[0])?;
        let left = read_copies(&self.lists[0], n, old.len(), out.len(), &mut self.copies)?;
        let n;
        (n, src) = number(src, out.len())?;
        for list in &mut self.lists[1..] {
            src = get_list(&mut self.dec, src, most, list)?;
        }
        let mut side = Correct {
            old,
            out,
            runs: &self.lists[1],
            values: &self.lists[2],
            left: n,
            same: 0,
            other: 0,
            bad: false,
        };
        side.next();
        if h.moved {
            let m = self.moved.get_or_insert_with(|| Box::new(Moved::new()));
            m.walk(old, &self.copies, &mut side);
        } else {
            for c in &self.copies {
                side.copy(c.new, c.old, c.len);
            }
        }
        if side.bad || side.left > 0 || side.other > 0 || !side.runs.is_empty() {
            return Err(Error::Corrupt);
        }
        if !side.values.is_empty() {
            return Err(Error::Corrupt);
        }
        src = self.rest(old, out, src, left, &h)?;
        if h.checksum {
            let c;
            (c, src) = src.split_first_chunk().ok_or(Error::Corrupt)?;
            if u32::from_le_bytes(*c) != crc32c::crc32c(out) {
                return Err(Error::Checksum);
            }
        }
        if !src.is_empty() {
            return Err(Error::Corrupt);
        }
        Ok(out.len())
    }

    /// Fills in the `left` bytes that are not in copies.
    fn rest<'a>(
        &mut self,
        old: &[u8],
        out: &mut [u8],
        mut src: &'a [u8],
        mut left: usize,
        h: &Header,
    ) -> Result<&'a [u8], Error> {
        let mut rest = Rest::new(&self.copies, old.len(), out.len());
        if h.after {
            match &mut self.dec.linked {
                Some(l) => l.reset(h.log),
                l => *l = Some(linked::Decoder::new(h.log)),
            }
        }
        while left > 0 {
            let most = if h.after { linked::MOST } else { 1 << h.log };
            let n = left.min(most);
            rest.block(n, &mut self.parts, &mut self.before);
            let mut text = match &mut self.dec.linked {
                Some(l) if h.after => {
                    self.text.clear();
                    for b in &self.before {
                        self.text.extend_from_slice(&old[b.clone()]);
                    }
                    l.learn(&self.text, h.mix);
                    let b;
                    (b, src) = block(src, n, true)?;
                    if b.raw != n {
                        return Err(Error::Corrupt);
                    }
                    l.decode(&b)?
                }
                _ => {
                    self.text.clear();
                    while self.text.len() < n {
                        let at = self.text.len();
                        let b;
                        (b, src) = block(src, n - at, false)?;
                        self.text.resize(at + b.raw, 0);
                        decode_block(&mut self.dec, &b, &mut self.text[at..])?;
                    }
                    &self.text
                }
            };
            for p in &self.parts {
                let part;
                (part, text) = text.split_at(p.len());
                out[p.clone()].copy_from_slice(part);
            }
            left -= n;
        }
        Ok(src)
    }
}

/// Reads `n` copies that fit an old version and a new one of these lengths. Returns how
/// many bytes of the new one are in none.
fn read_copies(
    list: &[u8],
    n: usize,
    old: usize,
    size: usize,
    copies: &mut Vec<Copied>,
) -> Result<usize, Error> {
    let mut list = list;
    copies.clear();
    for _ in 0..n {
        let new;
        (new, list) = number(list, size)?;
        copies.push(Copied {
            new,
            old: 0,
            len: 0,
        });
    }
    let (mut at, mut left) = (0, size);
    for c in copies.iter_mut() {
        let len;
        (len, list) = number(list, size)?;
        // So far this is the distance from the one before.
        c.new += at;
        c.len = len + SHORTEST;
        at = c.new + c.len;
        if at > size {
            return Err(Error::Corrupt);
        }
        left -= c.len;
    }
    let mut at = 0;
    for c in copies.iter_mut() {
        let (by, k) = varint::get(list).ok_or(Error::Corrupt)?;
        list = &list[k..];
        let by = (by >> 1) as i64 ^ -((by & 1) as i64);
        let from = (at as i64).checked_add(by).ok_or(Error::Corrupt)?;
        if from < 0 || from as u64 > old as u64 || c.len > old - from as usize {
            return Err(Error::Corrupt);
        }
        c.old = from as usize;
        at = c.old + c.len;
    }
    if !list.is_empty() {
        return Err(Error::Corrupt);
    }
    Ok(left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;
    use crate::{MAX_LEVEL, Options, compress, decompress};

    /// Lines of words, some of which come again.
    fn text(r: &mut Rng, n: usize) -> Vec<u8> {
        let mut s = Vec::new();
        while s.len() < n {
            if s.len() > 2000 && r.below(4) == 0 {
                let at = r.below(s.len() as u32 - 500) as usize;
                let len = 20 + r.below(400) as usize;
                s.extend_from_within(at..at + len);
            }
            for _ in 0..1 + r.below(12) {
                s.extend((0..1 + r.below(9)).map(|_| b'a' + r.exp().min(25.0) as u8));
                s.push(b' ');
            }
            s.push(b'\n');
        }
        s
    }

    /// Functions that call each other, and a table of where they are. Another version
    /// has some that are longer, where `grown` is not 0, so that all after them move.
    fn program(seed: u64, functions: u32, grown: u32) -> Vec<u8> {
        let mut sizes = Rng::new(seed);
        let mut grow = Rng::new(seed + grown as u64);
        let mut starts = vec![4096u32];
        for _ in 0..functions {
            let more = (grown > 0 && grow.below(30) == 0) as u32 * (1 + grow.below(90));
            let size = (40 + sizes.below(400) + more).next_multiple_of(4);
            starts.push(starts.last().unwrap() + size);
        }
        let mut s = vec![0; 64];
        for (i, w) in starts.windows(2).enumerate() {
            let mut r = Rng::new(seed + 1000 * i as u64);
            let end = s.len() + (w[1] - w[0]) as usize;
            while s.len() + 50 < end {
                let to = starts[r.below(functions) as usize];
                let op: &[u8] = [&[0xE8][..], &[0x0F, 0x84], &[0x8B, 0x0D]][r.below(3) as usize];
                s.extend_from_slice(op);
                let at = 4096 - 64 + s.len() as u32 + 4;
                s.extend_from_slice(&to.wrapping_sub(at).to_le_bytes());
                s.extend((0..r.below(40)).map(|_| 0x48 + r.below(40) as u8));
            }
            s.resize(end, 0xCC);
        }
        for &to in &starts {
            s.extend_from_slice(&to.to_le_bytes());
        }
        s
    }

    /// Another version: parts that are gone, new, somewhere else, or not quite the same.
    fn edit(r: &mut Rng, old: &[u8], times: u32) -> Vec<u8> {
        let mut s = old.to_vec();
        for _ in 0..times {
            let at = r.below(s.len() as u32 + 1) as usize;
            let most = [3, 40, 600, 9000][r.below(4) as usize];
            let to = (at + r.below(most) as usize).min(s.len());
            match r.below(6) {
                0 => drop(s.drain(at..to)),
                1 => {
                    let n = to - at;
                    s.splice(at..at, text(r, n));
                }
                2 => {
                    let part: Vec<u8> = s.drain(at..to).collect();
                    let at = r.below(s.len() as u32 + 1) as usize;
                    s.splice(at..at, part);
                }
                3 => s[at..to].iter_mut().step_by(7).for_each(|b| *b ^= 1),
                4 => s[at..to].iter_mut().for_each(|b| *b = r.next() as u8),
                _ => s.extend_from_within(at..to),
            }
        }
        s
    }

    fn pairs() -> Vec<[Vec<u8>; 2]> {
        let mut r = Rng::new(7);
        let noise: Vec<u8> = (0..70_000).map(|_| r.next() as u8).collect();
        let short = text(&mut r, 300);
        let long = text(&mut r, 200_000);
        let mut all = vec![
            [vec![], vec![]],
            [vec![], short.clone()],
            [short.clone(), vec![]],
            [short.clone(), short.clone()],
            [short[..15].to_vec(), short[..15].to_vec()],
            [short[..16].to_vec(), short[..16].to_vec()],
            [short[..17].to_vec(), short[1..17].to_vec()],
            [noise.clone(), long.clone()],
            [long.clone(), noise.clone()],
            [vec![0; 100_000], vec![0; 150_001]],
            [vec![b'a'; 150_001], vec![b'a'; 100_000]],
            [long[100_000..].to_vec(), long.clone()],
            [long.clone(), long[70_001..90_000].to_vec()],
            [program(1, 1500, 0), program(1, 1500, 1)],
            [program(2, 300, 1), program(2, 300, 2)],
        ];
        for base in [&short, &noise, &long, &all[13][0].clone()] {
            for times in [1, 8, 60] {
                all.push([base.clone(), edit(&mut r, base, times)]);
            }
        }
        all
    }

    #[test]
    fn round_trips() {
        let mut d = Decoder::new();
        let mut plain = Decoder::new().plain();
        let pairs = pairs();
        for level in 1..=MAX_LEVEL {
            let mut e = Encoder::new(level);
            let mut slow = Encoder::new(level).plain();
            for (i, [old, new]) in pairs.iter().enumerate() {
                let mut patch = Vec::new();
                e.encode_into(old, new, &mut patch);
                let mut same = Vec::new();
                slow.encode_into(old, new, &mut same);
                assert!(patch == same, "level {level} pair {i}");
                assert!(is_patch(&patch));
                assert_eq!(content_size(&patch), Ok(new.len() as u64));
                for d in [&mut d, &mut plain] {
                    let mut out = b"before".to_vec();
                    d.decode_into(old, &patch, &mut out, 0).unwrap();
                    assert!(out[6..] == new[..], "level {level} pair {i}");
                }
            }
        }
    }

    #[test]
    fn only_what_changed_takes_room() {
        let mut r = Rng::new(3);
        let old = text(&mut r, 300_000);
        assert!(make(&old, &old, 3).len() < 40);
        let mut new = old.clone();
        new.splice(100_000..100_010, *b"something else");
        new.drain(200_000..210_000);
        for level in 1..=MAX_LEVEL {
            let n = make(&old, &new, level).len();
            assert!(n < 80, "{n}");
        }
        // Nothing in common costs next to nothing.
        let other = text(&mut Rng::new(4), 300_000);
        let (patch, frame) = (
            make(&old, &other, 5).len(),
            compress(&other, &Options::default()).len(),
        );
        assert!(patch < frame + frame / 50, "{patch} {frame}");
    }

    /// Addresses that moved are predicted from level 2 on.
    #[test]
    fn moved_addresses_cost_little() {
        let (old, new) = (program(1, 1500, 0), program(1, 1500, 1));
        let [with, without] = [2, 1].map(|level| make(&old, &new, level).len());
        assert!(with * 4 < without, "{with} {without}");
    }

    #[test]
    fn the_old_version_has_to_be_right() {
        let old = text(&mut Rng::new(5), 5000);
        let new = edit(&mut Rng::new(6), &old, 3);
        let patch = make(&old, &new, 3);
        assert_eq!(apply(&old[1..], &patch), Err(Error::WrongOld));
        let mut other = old.clone();
        other.iter_mut().for_each(|b| *b ^= 1);
        assert_eq!(apply(&other, &patch), Err(Error::Checksum));
        let options = Options::default();
        assert_eq!(decompress(&patch, &options), Err(Error::NeedsOld));
        assert_eq!(crate::content_size(&patch), Err(Error::NeedsOld));
        let frame = compress(&new, &options);
        assert!(!is_patch(&frame));
        assert_eq!(apply(&old, &frame), Err(Error::Corrupt));

        let mut d = Decoder::new();
        let mut out = vec![];
        let most = new.len() - 1;
        assert!(d.decode_into(&old, &patch, &mut out, most).is_err());
        out.resize(most, 0);
        let small = Err(Error::OutputTooSmall);
        assert_eq!(d.decode_to_slice(&old, &patch, &mut out), small);
        out.resize(most + 50, 0);
        assert_eq!(d.decode_to_slice(&old, &patch, &mut out), Ok(new.len()));

        // Without a checksum, only the length is checked.
        let mut patch = Vec::new();
        Encoder::new(3)
            .checksum(false)
            .encode_into(&old, &new, &mut patch);
        assert_eq!(apply(&old, &patch).unwrap(), new);
        assert!(apply(&other, &patch).is_ok());
    }

    #[test]
    fn damage_is_an_error() {
        let mut r = Rng::new(8);
        let base = text(&mut r, 9000);
        let (a, b) = (program(3, 60, 0), program(3, 60, 1));
        let mut d = Decoder::new();
        for (old, new) in [(&base, &edit(&mut r, &base, 9)), (&a, &b)] {
            for level in [1, 2, 5, 9, 10] {
                let patch = make(old, new, level);
                for n in 0..patch.len() {
                    assert!(apply(old, &patch[..n]).is_err(), "{n}");
                }
                for _ in 0..1000 {
                    let mut bad = patch.clone();
                    for _ in 0..1 + r.below(3) {
                        let at = r.below(bad.len() as u32) as usize;
                        bad[at] = r.next() as u8;
                    }
                    let mut out = Vec::new();
                    if d.decode_into(old, &bad, &mut out, 1 << 20).is_ok() {
                        assert!(out == *new);
                    }
                }
            }
        }
    }
}
