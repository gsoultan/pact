//! Blocks that may refer to the blocks before them, for messages on one
//! connection.
//!
//! Both sides remember the last bytes of the content, as many as the frame says,
//! and what the blocks so far have taught them. To begin with that is the
//! dictionary (see `dict`).

use crate::dict;
use crate::mix::{self, Coded};
use crate::parse::ROOM;
use crate::{BLOCK_LZ, BLOCK_RAW, BlockRef, Error, learnt, put_checksum, put_type, varint};
use crate::{BLOCK_MIX, lzdec, lzenc, near};

/// The longest block.
pub(crate) const MOST: usize = dict::MOST;

/// Marks the types of blocks that refer to those before.
pub(crate) const AFTER: u8 = 64;

/// Marks the type of a block whose model starts over, as it was after the dictionary.
pub(crate) const ANEW: u8 = 8;

/// The longest body for a block of this type with `raw` bytes, or 0 for a type that
/// blocks which follow each other do not have.
pub(crate) fn longest(typ: u8, raw: usize) -> usize {
    const LZ: u8 = BLOCK_LZ | AFTER;
    const MIX: u8 = BLOCK_MIX | AFTER;
    const MIX_ANEW: u8 = MIX | ANEW;
    match typ {
        BLOCK_RAW => raw,
        LZ => raw - 1,
        MIX | MIX_ANEW => mix::longest(raw),
        _ => 0,
    }
}

/// The last part of the content, with the dictionary in front at first.
#[derive(Default)]
pub(crate) struct History {
    buf: Vec<u8>,
    /// Where the block starts that is not over.
    at: usize,
    /// How much is kept when the text moves to the front, and how long `buf` can
    /// be.
    keep: usize,
    most: usize,
}

impl History {
    fn start(&mut self, keep: usize, most: usize) {
        self.buf.clear();
        self.buf.extend_from_slice(dict::text());
        (self.at, self.keep, self.most) = (dict::LEN, keep, most);
    }

    /// Moves what has to be kept to the front if there is no room for `n` bytes
    /// after it. Returns how far.
    fn slide(&mut self, n: usize) -> usize {
        if self.at + n <= self.most {
            return 0;
        }
        let by = self.at - self.keep.min(self.at);
        self.buf.copy_within(by.., 0);
        self.buf.truncate(self.buf.len() - by);
        self.at -= by;
        by
    }
}

/// Writes blocks that follow each other.
pub(crate) struct Encoder {
    history: History,
    log: u32,
    coder: Coder,
}

enum Coder {
    Near(near::Encoder),
    Lz(Box<lzenc::Encoder>),
    Mix(Box<mix::LinkedEncoder>),
}

impl Coder {
    fn new(level: u32) -> Self {
        match level {
            ..=1 => Coder::Near(near::Encoder::new()),
            10.. => Coder::Mix(Box::new(mix::LinkedEncoder::new())),
            _ => Coder::Lz(Box::new(lzenc::Encoder::new(level))),
        }
    }

    fn link(&mut self, log: u32) {
        match self {
            Coder::Near(e) => e.link(),
            Coder::Lz(e) => e.link(log),
            Coder::Mix(e) => e.reset(),
        }
    }

    /// Appends the body of a block to `dst`. It is what `text` has from `from` on, less
    /// [`ROOM`] bytes at the end. Returns its type, or
    /// None, leaving `dst` as it was, if it is better stored as it is. For most types
    /// that is if the body would take `max` bytes or more.
    fn encode(
        &mut self,
        dst: &mut Vec<u8>,
        text: &mut [u8],
        from: usize,
        max: usize,
        reach: usize,
    ) -> Option<u8> {
        let end = text.len() - ROOM;
        let less = match self {
            Coder::Near(e) => {
                let at = dst.len();
                let less = e.encode_linked(dst, text, from..end) && dst.len() - at < max;
                if !less {
                    dst.truncate(at);
                }
                less
            }
            Coder::Lz(e) => {
                let less = e.encode_with_room(dst, text, from..end, max);
                if less {
                    e.commit();
                }
                less
            }
            Coder::Mix(e) => {
                return match e.encode(dst, &mut text[..end], from, reach) {
                    Coded::On => Some(BLOCK_MIX | AFTER),
                    Coded::Anew => Some(BLOCK_MIX | AFTER | ANEW),
                    Coded::Not => None,
                };
            }
        };
        less.then_some(BLOCK_LZ | AFTER)
    }

    /// Learns from `text[from..]`, less the last [`ROOM`] bytes, which the decoder has.
    fn learn(&mut self, scratch: &mut Vec<u8>, text: &mut [u8], from: usize, reach: usize) {
        let end = text.len() - ROOM;
        match self {
            // What it would write is of no use, but on the way it finds all places.
            Coder::Lz(e) => {
                let at = scratch.len();
                if e.encode_with_room(scratch, text, from..end, usize::MAX / 2) {
                    scratch.truncate(at);
                }
            }
            Coder::Mix(e) => e.learn(&mut text[..end], from, reach),
            Coder::Near(_) => unreachable!("not made for patches"),
        }
    }

    fn slide(&mut self, by: usize) {
        match self {
            Coder::Near(e) => e.slide(by),
            Coder::Lz(e) => e.slide(by),
            Coder::Mix(e) => e.slide(by),
        }
    }
}

impl Encoder {
    pub(crate) fn new(level: u32, log: u32) -> Self {
        let mut e = Encoder {
            history: History::default(),
            log,
            coder: Coder::new(level),
        };
        e.reset();
        e
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        self.coder = match self.coder {
            Coder::Near(e) => Coder::Near(e.plain()),
            Coder::Lz(e) => Coder::Lz(Box::new(e.plain())),
            Coder::Mix(e) => Coder::Mix(Box::new(e.plain())),
        };
        self
    }

    /// The same for blocks that may refer to others `1 << log` bytes back.
    pub(crate) fn reset_to(&mut self, log: u32) {
        self.log = log;
        self.reset();
    }

    /// Gets ready for the next frame.
    pub(crate) fn reset(&mut self) {
        let reach = 1 << self.log;
        let (keep, last) = match self.coder {
            // The decoder's model finds all that is in reach, so this one has to.
            Coder::Mix(_) => (reach, reach + reach / 2),
            // No block starts further on than what it may refer to goes back, so
            // nothing has to check for that.
            _ => (reach / 4 * 3, reach),
        };
        self.history.start(keep, last + MOST + ROOM);
        self.coder.link(self.log);
    }

    /// The block being gathered.
    pub(crate) fn block(&self) -> &[u8] {
        &self.history.buf[self.history.at..]
    }

    /// Adds as much of `data` to the block as fits. Returns how much that is.
    pub(crate) fn add(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(MOST - self.block().len());
        let buf = &mut self.history.buf;
        if buf.capacity() < self.history.most && buf.len() + n + ROOM > buf.capacity() {
            // Not more than it can ever need.
            let more = buf.capacity().max(n + ROOM);
            let more = more.min(self.history.most - buf.len());
            buf.reserve_exact(more);
        }
        buf.extend_from_slice(&data[..n]);
        n
    }

    /// Ends the block and appends it to `dst`. See [`crate::put_block`].
    pub(crate) fn put(&mut self, dst: &mut Vec<u8>, checksum: bool, expected: usize) {
        let h = &mut self.history;
        let (from, raw) = (h.at, h.buf.len() - h.at);
        let at = dst.len();
        // Most often the length of the body takes as many bytes as that of the
        // block.
        put_type(dst, BLOCK_RAW, raw, expected);
        let head = dst.len();
        let room = varint::len(raw as u64);
        let body = head + room;
        dst.resize(body, 0);
        // All that is shorter than this makes a block shorter than a raw one.
        let max = raw.saturating_sub(room);
        h.buf.extend_from_slice(&[0; ROOM]);
        let typ = (self.coder).encode(dst, &mut h.buf, from, max, 1 << self.log);
        h.buf.truncate(from + raw);
        if let Some(typ) = typ {
            dst[at] |= typ;
            let n = dst.len() - body;
            let k = varint::len(n as u64);
            if k > room {
                dst.push(0);
            }
            dst.copy_within(body..body + n, head + k);
            dst.truncate(head + k + n);
            varint::set(dst, head, n as u64);
        } else {
            dst.truncate(head);
            dst.extend_from_slice(&h.buf[from..]);
        }
        put_checksum(dst, &h.buf[from..], checksum);
        self.advance();
    }

    /// Takes in text that the decoder has, too. There must be no block being gathered.
    /// `scratch` is as before then.
    pub(crate) fn learn(&mut self, text: &[u8], scratch: &mut Vec<u8>) {
        for part in text.chunks(MOST) {
            self.add(part);
            let h = &mut self.history;
            let n = h.buf.len();
            h.buf.extend_from_slice(&[0; ROOM]);
            (self.coder).learn(scratch, &mut h.buf, h.at, 1 << self.log);
            h.buf.truncate(n);
            self.advance();
        }
    }

    /// Goes on after the block.
    fn advance(&mut self) {
        let h = &mut self.history;
        h.at = h.buf.len();
        if h.at + MOST + ROOM > h.most {
            let by = h.slide(h.most);
            self.coder.slide(by);
        }
    }
}

/// Reads blocks that follow each other.
pub(crate) struct Decoder {
    /// The last part of the content, with the dictionary in front at first. It only
    /// grows: what is after `at` is of no use.
    buf: Vec<u8>,
    /// Where the next block starts.
    at: usize,
    /// How far back a block may refer.
    reach: usize,
    lz: Box<lzdec::Decoder>,
    learnt: Box<learnt::Decoder>,
    /// There from the first block that needs it.
    mix: Option<Box<mix::LinkedDecoder>>,
}

impl Decoder {
    pub(crate) fn new(log: u32) -> Self {
        let mut d = Decoder {
            buf: Vec::new(),
            at: 0,
            reach: 0,
            lz: Box::default(),
            learnt: learnt::Decoder::new(),
            mix: None,
        };
        d.start(log);
        d
    }

    /// The same without the code for newer CPUs.
    #[cfg(test)]
    pub(crate) fn plain(mut self) -> Self {
        *self.lz = std::mem::take(&mut *self.lz).plain();
        self.mix = Some(Box::new(mix::LinkedDecoder::new(dict::text()).plain()));
        self
    }

    fn start(&mut self, log: u32) {
        self.reach = 1 << log;
        self.at = 0;
        self.room(dict::LEN).copy_from_slice(dict::text());
        self.at = dict::LEN;
    }

    /// Gets ready for the next frame.
    pub(crate) fn reset(&mut self, log: u32) {
        self.start(log);
        self.learnt.reset();
        if let Some(m) = &mut self.mix {
            m.reset();
        }
    }

    /// The place for the next `n` bytes, up to [`MOST`].
    fn room(&mut self, n: usize) -> &mut [u8] {
        let most = self.reach + self.reach / 2 + MOST + lzdec::OUT_SLACK;
        let mut end = self.at + n + lzdec::OUT_SLACK;
        if end > most {
            let by = self.at - self.reach;
            self.buf.copy_within(by..self.at, 0);
            self.at = self.reach;
            end -= by;
            if let Some(m) = &mut self.mix {
                m.slide(by);
            }
        }
        if end > self.buf.len() {
            if end > self.buf.capacity() {
                // Not more than it can ever need.
                let to = (2 * self.buf.capacity()).clamp(end, most);
                self.buf.reserve_exact(to - self.buf.len());
            }
            self.buf.resize(end, 0);
        }
        &mut self.buf[self.at..self.at + n]
    }

    /// Takes in text that the encoder has, too. `mix` is whether mix blocks come after it.
    pub(crate) fn learn(&mut self, text: &[u8], mix: bool) {
        for part in text.chunks(MOST) {
            self.room(part.len()).copy_from_slice(part);
            let end = self.at + part.len();
            if mix {
                let text = &mut self.buf[..end];
                let at = self.at;
                let mix = (self.mix)
                    .get_or_insert_with(|| Box::new(mix::LinkedDecoder::new(&text[..at])));
                mix.learn(text, at, self.reach);
            }
            self.at = end;
        }
    }

    /// The content of the next block. After an error there is no going on.
    pub(crate) fn decode(&mut self, b: &BlockRef) -> Result<&[u8], Error> {
        let to = self.room(b.raw);
        if b.typ & !ANEW == BLOCK_MIX | AFTER {
            let (text, anew) = (&mut self.buf[..self.at + b.raw], b.typ & ANEW != 0);
            let mix = (self.mix)
                .get_or_insert_with(|| Box::new(mix::LinkedDecoder::new(&text[..self.at])));
            mix.decode(text, self.at, self.reach, b.body, anew)?;
        } else if b.typ == BLOCK_RAW {
            to.copy_from_slice(b.body);
            if let Some(m) = &mut self.mix {
                m.note(&self.buf[..self.at + b.raw], self.at);
            }
        } else {
            let first = self.at.saturating_sub(self.reach);
            let from = self.at - first;
            let text = &mut self.buf[first..self.at + b.raw + lzdec::OUT_SLACK];
            let block = from..from + b.raw;
            (self.lz).decode_linked(&mut self.learnt, text, block, b.body)?;
        }
        let end = self.at + b.raw;
        let text = &self.buf[self.at..end];
        self.at = end;
        match b.crc {
            Some(c) if crc32c::crc32c(text) != c => Err(Error::Checksum),
            _ => Ok(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;
    use crate::{MAX_LEVEL, parse_block_header};

    /// Messages that have much in common, with others that have nothing.
    fn messages(seed: u64, total: usize) -> Vec<Vec<u8>> {
        let mut r = Rng::new(seed);
        let words: Vec<Vec<u8>> = (0..300)
            .map(|_| {
                let n = 2 + r.below(9) as usize;
                (0..n).map(|_| b'a' + r.exp().min(25.0) as u8).collect()
            })
            .collect();
        let (mut all, mut n) = (Vec::<Vec<u8>>::new(), 0);
        while n < total {
            let most = [3, 40, 300, 4000, 20_000, MOST as u32][r.below(6) as usize];
            let len = 1 + r.below(most) as usize;
            let mut m = Vec::new();
            match r.below(12) {
                0 => m.extend((0..len).map(|_| r.next() as u8)),
                1 => m.resize(len, r.next() as u8),
                2 if !all.is_empty() => {
                    m.clone_from(&all[r.below(all.len() as u32) as usize]);
                    let i = r.below(m.len() as u32) as usize;
                    m[i] = m[i].wrapping_add(1);
                }
                3 => m.extend((0..len as u32).flat_map(|i| (i * 7).to_le_bytes())),
                // Runs of random bytes that come again.
                4 => {
                    let part: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
                    m.extend_from_slice(&part);
                    m.extend_from_slice(&part);
                }
                _ => {
                    while m.len() < len {
                        let i = (r.exp() * 40.0) as usize % words.len();
                        m.extend_from_slice(&words[i]);
                        m.push(b" ,:\n"[r.below(4) as usize]);
                        if r.below(5) == 0 {
                            m.extend_from_slice(r.below(100_000).to_string().as_bytes());
                        }
                    }
                }
            }
            m.truncate(MOST);
            n += m.len();
            all.push(m);
        }
        all
    }

    fn put(e: &mut Encoder, m: &[u8]) -> Vec<u8> {
        assert_eq!(e.add(m), m.len());
        let mut dst = Vec::new();
        e.put(&mut dst, true, MOST);
        dst
    }

    /// What `d` makes of a block that [`put`] wrote, or of one that is damaged.
    fn get<'a>(d: &'a mut Decoder, b: &[u8]) -> Result<&'a [u8], Error> {
        let mut head = [0; crate::BLOCK_HEADER_LEN + 2];
        let n = head.len().min(b.len());
        head[..n].copy_from_slice(&b[..n]);
        let ((typ, raw, cl), at) = parse_block_header(&head, MOST, true)?;
        let body = b.get(at..at + cl).ok_or(Error::Corrupt)?;
        let crc = b.get(at + cl..at + cl + 4).ok_or(Error::Corrupt)?;
        let crc = Some(u32::from_le_bytes(crc.try_into().unwrap()));
        d.decode(&BlockRef {
            typ,
            raw,
            body,
            crc,
        })
    }

    fn round_trips(level: u32, log: u32, total: usize) {
        let mut encoders = [Encoder::new(level, log), Encoder::new(level, log).plain()];
        let mut decoders = [Decoder::new(log), Decoder::new(log).plain()];
        // The second frame must not depend on the first.
        for frame in 0..2 {
            for (i, m) in messages(level as u64 + frame, total).iter().enumerate() {
                let [b, same] = encoders.each_mut().map(|e| put(e, m));
                assert!(b == same, "level {level} log {log} message {i}");
                for d in &mut decoders {
                    let back = get(d, &b);
                    assert!(back == Ok(&m[..]), "level {level} log {log} message {i}");
                }
            }
            for e in &mut encoders {
                e.reset();
            }
            for d in &mut decoders {
                d.reset(log);
            }
        }
    }

    #[test]
    fn levels_round_trip() {
        for level in 1..=MAX_LEVEL {
            let total = if level < 8 { 1_500_000 } else { 300_000 };
            round_trips(level, 16, total);
            round_trips(level, 18, total);
        }
    }

    /// A frame is the same whatever the encoder made before it.
    #[test]
    fn frames_start_over() {
        for level in 1..=MAX_LEVEL {
            let mut used = Encoder::new(level, 16);
            for m in messages(1, 200_000) {
                put(&mut used, &m);
            }
            used.reset();
            let mut fresh = Encoder::new(level, 16);
            for m in messages(2, 100_000) {
                assert!(put(&mut used, &m) == put(&mut fresh, &m), "level {level}");
            }
        }
    }

    /// Each message is like the one before, so it takes next to nothing.
    #[test]
    fn repeats_are_short() {
        let mut r = Rng::new(8);
        let m: Vec<u8> = (0..4096).map(|_| r.next() as u8).collect();
        for level in 1..=MAX_LEVEL {
            let mut e = Encoder::new(level, 16);
            put(&mut e, &m);
            // Level 10 has to learn that it can trust them.
            let n: usize = (0..40).map(|_| put(&mut e, &m).len()).sum();
            assert!(n < 40 * 200, "level {level}: {n}");
        }
    }

    #[test]
    fn damage_never_panics() {
        let mut r = Rng::new(5);
        let all = messages(3, 150_000);
        for level in [1, 2, 6, 8, 10] {
            let mut e = Encoder::new(level, 16);
            let blocks: Vec<_> = all.iter().map(|m| put(&mut e, m)).collect();
            for _ in 0..if level < 10 { 150 } else { 15 } {
                for mut d in [Decoder::new(16), Decoder::new(16).plain()] {
                    // After some blocks that are as they should be.
                    let from = r.below(blocks.len() as u32) as usize;
                    let good = from.saturating_sub(4);
                    for b in &blocks[good..from] {
                        if get(&mut d, b).is_err() {
                            // There is no going on.
                            d.reset(16);
                        }
                    }
                    let mut b = blocks[from].clone();
                    for _ in 0..1 + r.below(3) {
                        // Mostly near the start, where the heads are.
                        let most = if r.below(2) == 0 { 24 } else { b.len() as u32 };
                        let i = r.below(most.min(b.len() as u32)) as usize;
                        b[i] = r.next() as u8;
                    }
                    let _ = get(&mut d, &b);
                }
            }
        }
    }
}
