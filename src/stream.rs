//! Streaming compression over [`std::io`], for data that arrives in pieces:
//! network transfer, pipes, logs, or anything too large to hold in memory.
//!
//! [`Encoder`] wraps a [`Write`] and [`Decoder`] wraps a [`Read`]. Both keep
//! one block in memory (4 to 64 MiB by default, depending on the level), and
//! neither allocates once warmed up.
//!
//! ```
//! use std::io::{Read, Write};
//!
//! let mut enc = pressa::stream::Encoder::new(Vec::new(), 3);
//! enc.write_all(b"first message ")?;
//! enc.flush()?; // everything written so far can now be decoded
//! enc.write_all(b"second message")?;
//! let frame = enc.finish()?;
//!
//! let mut out = String::new();
//! pressa::stream::Decoder::new(&frame[..]).read_to_string(&mut out)?;
//! assert_eq!(out, "first message second message");
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! The encoder writes an ordinary pressa frame, so [`crate::decompress`] reads
//! it too. Unless a size is pledged with [`Encoder::pledged_size`], the
//! frame header marks its content size as unknown, which the format allows.
//!
//! For real-time links, call [`Write::flush`] at each message boundary: it
//! ends the current block so the receiver can decode everything sent so far.
//! Blocks are independent, so very small flushed blocks compress less well
//! than full ones. On a connection that lasts, [`Encoder::history`] lets them refer
//! to those before:
//!
//! ```
//! use std::io::{Read, Write};
//!
//! let message = |id: u32| format!(r#"{{"id":{id},"kind":"greeting","text":"hello"}}"#);
//! let mut enc = pressa::stream::Encoder::new(Vec::new(), 3).history(16);
//! for id in 0..100 {
//!     enc.write_all(message(id).as_bytes())?;
//!     enc.flush()?;
//! }
//! let frame = enc.finish()?;
//! assert!(frame.len() < 100 * 15);
//!
//! // On untrusted input, `max_block_log` limits what the sender can ask for.
//! let mut dec = pressa::stream::Decoder::new(&frame[..]).max_block_log(16);
//! let mut all = String::new();
//! dec.read_to_string(&mut all)?;
//! assert!(all.starts_with(&message(0)) && all.ends_with(&message(99)));
//! # Ok::<(), std::io::Error>(())
//! ```

use std::io::{self, Read, Write};

use crate::{
    BLOCK_HEADER_LEN, BlockInfo, BlockRef, Dec, END_MARK, Engine, Error, HEAD, HEADER_LEN, Header,
    MAX_BLOCK_LOG, MAX_HISTORY_LOG, MIN_BLOCK_LOG, MIN_HISTORY_LOG, block_log_for, columns,
    decode_block, lengths, level_or_default, linked, parse_block_header, write_blocks,
};

fn invalid(e: Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// Compresses everything written to it into one pressa frame on `W`.
///
/// Input is gathered into blocks and each full block is compressed and
/// written as it fills. [`flush`](Write::flush) compresses and writes the
/// partial block too. Call [`finish`](Self::finish) at the end: it writes the
/// last block and the frame's end mark. Dropping an encoder without calling
/// it leaves the frame unterminated, and decoders will report it as cut off.
///
/// After an error from the writer, all further calls fail: what was written may
/// have a hole in it.
pub struct Encoder<W: Write> {
    w: W,
    enc: Coder,
    level: u32,
    checksum: bool,
    /// 0 for the default.
    block_log: u32,
    logs: bool,
    pledged: Option<u64>,
    started: bool,
    /// The writer failed, so there is no going on.
    broken: bool,
    consumed: u64,
    buf: Vec<u8>,
    out: Vec<u8>,
}

/// What makes the blocks.
enum Coder {
    Alone(Box<Engine>),
    /// Each may refer to those before it. This gathers the next block, too.
    Linked(Box<linked::Encoder>, u32),
}

impl<W: Write> Encoder<W> {
    /// An encoder for a level from 1 to [`crate::MAX_LEVEL`] (0 for the
    /// default), with checksums on and the level's own block size (see
    /// [`crate::Options::block_log`]).
    pub fn new(w: W, level: u32) -> Self {
        let level = level_or_default(level);
        Encoder {
            w,
            enc: Coder::Alone(Box::new(Engine::new(level))),
            level,
            checksum: true,
            block_log: 0,
            logs: false,
            pledged: None,
            started: false,
            broken: false,
            consumed: 0,
            buf: Vec::new(),
            out: Vec::new(),
        }
    }

    /// Turns per-block checksums on or off. Takes effect only before the
    /// first write.
    pub fn checksum(mut self, on: bool) -> Self {
        if !self.started {
            self.checksum = on;
        }
        self
    }

    /// Sets the block size to `1 << log` bytes, 16 to 26. Smaller blocks use
    /// less memory on both ends and reach the receiver sooner, at some cost
    /// in ratio. Takes effect only before the first write.
    pub fn block_log(mut self, log: u32) -> Self {
        if !self.started {
            self.block_log = log;
        }
        self
    }

    /// Turns splitting logs into columns on or off; see [`crate::Options::logs`]. Has no
    /// effect with [`history`](Self::history). Takes effect only before the first write.
    pub fn logs(mut self, on: bool) -> Self {
        if !self.started {
            self.logs = on;
            if let Coder::Alone(e) = &mut self.enc {
                e.split = on.then(|| Box::new(columns::Split::new()));
            }
        }
        self
    }

    /// The size of whole blocks, as a power of two.
    fn log(&self) -> u32 {
        block_log_for(self.level, self.block_log, self.logs)
    }

    /// Lets every block refer to the last `1 << log` bytes before it, 16 to 22 (odd
    /// numbers are rounded up), and to what the blocks so far have taught. Messages
    /// on one connection are much alike, so with this they get much smaller. Both
    /// sides remember as much, and somewhat more, for as long as the frame goes on.
    /// Blocks have 64 KiB at most. They can no longer be decoded on several threads.
    /// Level 1 always takes 16. 0 makes blocks independent again. Takes effect only before the first write.
    pub fn history(mut self, log: u32) -> Self {
        if !self.started {
            self.enc = match log {
                0 => Coder::Alone(Box::new(Engine::new(self.level).logs(self.logs))),
                _ => {
                    // Level 1 looks no further back than that.
                    let log = if self.level == 1 {
                        MIN_HISTORY_LOG
                    } else {
                        log
                    };
                    let log = log
                        .clamp(MIN_HISTORY_LOG, MAX_HISTORY_LOG)
                        .next_multiple_of(2);
                    let e = linked::Encoder::new(self.level, log);
                    Coder::Linked(Box::new(e), log)
                }
            };
        }
        self
    }

    /// Promises that exactly `n` bytes will be written, so the frame header
    /// stores the size and receivers can size their buffers. Writing more,
    /// or finishing with fewer, is an error. Takes effect only before the
    /// first write.
    pub fn pledged_size(mut self, n: u64) -> Self {
        if !self.started {
            self.pledged = Some(n);
        }
        self
    }

    /// The writer underneath.
    pub fn get_ref(&self) -> &W {
        &self.w
    }

    /// The writer underneath. Writing to it directly corrupts the frame.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.w
    }

    /// The number of uncompressed bytes taken so far in this frame.
    pub fn total_in(&self) -> u64 {
        self.consumed
    }

    fn header(&self) -> Header {
        Header {
            checksum: self.checksum,
            block_log: match self.enc {
                Coder::Alone(_) => self.log(),
                Coder::Linked(..) => MIN_BLOCK_LOG,
            },
            history: match self.enc {
                Coder::Alone(_) => None,
                Coder::Linked(_, log) => Some(log),
            },
            size: self.pledged,
        }
    }

    fn start(&mut self) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::other("pressa: the writer failed before"));
        }
        if !self.started {
            self.started = true;
            self.out.clear();
            self.header().write(&mut self.out);
            self.send()?;
        }
        Ok(())
    }

    /// Writes what is in `out`.
    fn send(&mut self) -> io::Result<()> {
        let res = self.w.write_all(&self.out);
        self.broken = res.is_err();
        res
    }

    /// Compresses `raw`, which comes after `done` bytes of content, as one block
    /// and writes it.
    fn emit(&mut self, raw: &[u8], done: u64) -> io::Result<()> {
        self.out.clear();
        let h = self.header();
        if let Coder::Alone(e) = &mut self.enc {
            write_blocks(e, raw, &mut self.out, self.checksum, |p| {
                h.block(done + p as u64)
            });
        }
        self.send()
    }

    fn emit_buffered(&mut self) -> io::Result<()> {
        let h = self.header();
        if let Coder::Linked(e, _) = &mut self.enc {
            let n = e.block().len();
            if n == 0 {
                return Ok(());
            }
            self.out.clear();
            let expected = h.block(self.consumed - n as u64);
            e.put(&mut self.out, self.checksum, expected);
            return self.send();
        }
        if self.buf.is_empty() {
            return Ok(());
        }
        let buf = std::mem::take(&mut self.buf);
        let res = self.emit(&buf, self.consumed - buf.len() as u64);
        self.buf = buf;
        self.buf.clear();
        res
    }

    /// Writes the last block and the end mark, flushes, and returns the
    /// writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.end_frame()?;
        Ok(self.w)
    }

    /// Ends the current frame like [`finish`](Self::finish) but keeps the
    /// encoder, so the next write starts a new frame on the same writer
    /// with the same settings and warm buffers. Useful for sending one frame
    /// per message on a long-lived connection. A pledged size applies to
    /// the first frame only.
    pub fn end_frame(&mut self) -> io::Result<()> {
        self.start()?;
        self.emit_buffered()?;
        if let Some(n) = self.pledged
            && n != self.consumed
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pressa: fewer bytes written than pledged",
            ));
        }
        if self.pledged.is_none() {
            self.out.clear();
            self.out.push(END_MARK);
            self.send()?;
        }
        self.pledged = None;
        self.started = false;
        self.consumed = 0;
        if let Coder::Linked(e, _) = &mut self.enc {
            e.reset();
        }
        self.w.flush()
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.start()?;
        if let Some(n) = self.pledged
            && self.consumed + data.len() as u64 > n
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pressa: more bytes written than pledged",
            ));
        }
        if let Coder::Linked(e, _) = &mut self.enc {
            let n = e.add(data);
            self.consumed += n as u64;
            if e.block().len() == linked::MOST {
                self.emit_buffered()?;
            }
            return Ok(n);
        }
        let block = 1 << self.log();
        if self.buf.is_empty() && data.len() >= block {
            // A whole block is at hand: compress it without copying.
            self.emit(&data[..block], self.consumed)?;
            self.consumed += block as u64;
            return Ok(block);
        }
        if self.buf.capacity() < block {
            self.buf.reserve_exact(block - self.buf.len());
        }
        let n = data.len().min(block - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        self.consumed += n as u64;
        if self.buf.len() == block {
            self.emit_buffered()?;
        }
        Ok(n)
    }

    /// Compresses and writes any partial block, then flushes the writer, so
    /// that a decoder can read everything written so far.
    fn flush(&mut self) -> io::Result<()> {
        self.start()?;
        self.emit_buffered()?;
        self.w.flush()
    }
}

/// Decompresses one pressa frame read from `R`, a block at a time.
///
/// Reads stop at the frame's end mark, and the reader is left just past it,
/// so a frame can be followed by other data. Frame headers asking for
/// blocks larger than [`max_block_log`](Self::max_block_log) are refused,
/// which bounds the memory a sender can make the decoder use.
///
/// After an error inside a frame, all further reads fail: what follows would
/// have a hole in front of it.
///
/// The reader is read in small pieces (headers byte by byte); wrap an
/// unbuffered source such as a socket in a [`std::io::BufReader`].
pub struct Decoder<R: Read> {
    r: R,
    dec: Dec,
    max_block_log: u32,
    started: bool,
    done: bool,
    /// Something went wrong inside the frame, so there is no going on.
    broken: bool,
    header: Header,
    produced: u64,
    body: Vec<u8>,
    out: Vec<u8>,
    out_len: usize,
    pos: usize,
}

impl<R: Read> Decoder<R> {
    /// A decoder that accepts any block size the format allows (up to
    /// 64 MiB).
    pub fn new(r: R) -> Self {
        Decoder {
            r,
            dec: Dec::default(),
            max_block_log: MAX_BLOCK_LOG,
            started: false,
            done: false,
            broken: false,
            header: Header::default(),
            produced: 0,
            body: Vec::new(),
            out: Vec::new(),
            out_len: 0,
            pos: 0,
        }
    }

    /// Refuses frames whose blocks may exceed `1 << log` bytes, or may refer to more
    /// than that before them. Use it on
    /// untrusted input to cap memory; the default allows the format's
    /// largest, 26.
    pub fn max_block_log(mut self, log: u32) -> Self {
        self.max_block_log = log.min(MAX_BLOCK_LOG);
        self
    }

    /// The content size stored in the frame header, if the sender stored
    /// one. Known once the first read has returned.
    pub fn content_size(&self) -> Option<u64> {
        self.header.size
    }

    /// The reader underneath.
    pub fn get_ref(&self) -> &R {
        &self.r
    }

    /// The reader underneath. Reading from it directly corrupts the frame.
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.r
    }

    /// Prepares to read another frame from the same reader once this one
    /// has been read to its end, keeping the warm buffers. Returns false,
    /// and changes nothing, if the current frame is not finished.
    pub fn next_frame(&mut self) -> bool {
        if !self.done {
            return false;
        }
        self.started = false;
        self.done = false;
        self.produced = 0;
        self.header.size = None;
        true
    }

    /// Returns the reader, positioned just past the frame if it was read to
    /// the end.
    pub fn into_inner(self) -> R {
        self.r
    }

    /// Reads a number a byte at a time. Returns the end of `buf` after it.
    fn number(r: &mut R, buf: &mut [u8], mut at: usize) -> io::Result<usize> {
        loop {
            let b = buf
                .get_mut(at..at + 1)
                .ok_or_else(|| invalid(Error::Corrupt))?;
            r.read_exact(b)?;
            at += 1;
            if b[0] < 0x80 {
                return Ok(at);
            }
        }
    }

    fn start(&mut self) -> io::Result<()> {
        let mut h = [0u8; HEADER_LEN];
        self.r.read_exact(&mut h[..1])?;
        self.broken = true;
        self.r.read_exact(&mut h[1..HEAD])?;
        let head = Header::parse_head(h.first_chunk().unwrap()).map_err(invalid)?;
        if head.size.is_some() {
            Self::number(&mut self.r, &mut h, HEAD)?;
        }
        let (header, _) = Header::parse(&h).map_err(invalid)?;
        if header.block_log.max(header.history.unwrap_or(0)) > self.max_block_log {
            return Err(invalid(Error::Corrupt));
        }
        self.dec.start(&header);
        self.header = header;
        self.started = true;
        self.broken = false;
        Ok(())
    }

    /// Reads the next block's header, body and checksum. Returns `None` at the
    /// end of the frame, which counts as broken until the block is decoded.
    fn next_block(&mut self) -> io::Result<Option<(BlockInfo, Option<u32>)>> {
        if self.header.size == Some(self.produced) {
            self.done = true;
            return Ok(None);
        }
        let mut h = [0u8; BLOCK_HEADER_LEN + 2];
        self.r.read_exact(&mut h[..1])?;
        self.broken = true;
        if h[0] == END_MARK && self.header.size.is_none() {
            self.done = true;
            self.broken = false;
            return Ok(None);
        }
        let mut at = 1;
        for _ in 0..lengths(h[0]) {
            at = Self::number(&mut self.r, &mut h, at)?;
        }
        let expected = self.header.block(self.produced);
        let linked = self.header.history.is_some();
        let (info, _) = parse_block_header(&h[..at], expected, linked).map_err(invalid)?;
        let (_, _, cl) = info;
        if self.body.len() < cl {
            self.body.resize(cl, 0);
        }
        self.r.read_exact(&mut self.body[..cl])?;
        let crc = if self.header.checksum {
            let mut c = [0u8; 4];
            self.r.read_exact(&mut c)?;
            Some(u32::from_le_bytes(c))
        } else {
            None
        };
        Ok(Some((info, crc)))
    }
}

impl<R: Read> Read for Decoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pos < self.out_len {
                let n = buf.len().min(self.out_len - self.pos);
                buf[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            if self.broken {
                return Err(invalid(Error::Corrupt));
            }
            if !self.started {
                self.start()?;
            }
            let Some(((typ, raw, cl), crc)) = self.next_block()? else {
                return Ok(0);
            };
            let b = BlockRef {
                typ,
                raw,
                body: &self.body[..cl],
                crc,
            };
            self.produced += raw as u64;
            if buf.len() >= raw {
                // The caller has room: decode straight into its buffer.
                decode_block(&mut self.dec, &b, &mut buf[..raw]).map_err(invalid)?;
                self.broken = false;
                if raw > 0 {
                    return Ok(raw);
                }
                continue;
            }
            if self.out.len() < raw {
                self.out.resize(raw, 0);
            }
            decode_block(&mut self.dec, &b, &mut self.out[..raw]).map_err(invalid)?;
            self.broken = false;
            self.out_len = raw;
            self.pos = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;
    use crate::{Options, compress, content_size, decompress};

    fn sample(n: usize) -> Vec<u8> {
        let mut r = Rng::new(11);
        let mut src: Vec<u8> = (0..n)
            .map(|_| b"pact stream "[r.below(12) as usize])
            .collect();
        if n > 40_000 {
            src.copy_within(..20_000, n / 2);
        }
        src
    }

    fn encode(src: &[u8], chunk: usize, level: u32) -> Vec<u8> {
        let mut e = Encoder::new(Vec::new(), level).block_log(16);
        for c in src.chunks(chunk.max(1)) {
            e.write_all(c).unwrap();
        }
        e.finish().unwrap()
    }

    fn decode(frame: &[u8], chunk: usize) -> io::Result<Vec<u8>> {
        let mut d = Decoder::new(frame);
        let mut out = Vec::new();
        let mut buf = vec![0u8; chunk];
        loop {
            match d.read(&mut buf)? {
                0 => return Ok(out),
                n => out.extend_from_slice(&buf[..n]),
            }
        }
    }

    #[test]
    fn logs_are_split_when_asked() {
        let src = crate::columns::tests::log(3, 500_000);
        let encode = |e: Encoder<Vec<u8>>| {
            let mut e = e;
            for c in src.chunks(70_000) {
                e.write_all(c).unwrap();
            }
            e.finish().unwrap()
        };
        let new = || Encoder::new(Vec::new(), 3);
        let usual = encode(new());
        let logs = encode(new().logs(true));
        assert!(logs.len() < usual.len() * 9 / 10);
        // The order of the settings does not matter.
        let small = encode(new().logs(true).block_log(17));
        assert!(small == encode(new().block_log(17).history(16).logs(true).history(0)));
        assert!(encode(new().logs(true).history(16)) == encode(new().history(16)));
        for frame in [&logs, &small] {
            assert!(decode(frame, 4096).unwrap() == src);
            assert!(decompress(frame, &Options::default()).unwrap() == src);
        }
    }

    #[test]
    fn round_trips_in_any_chunking() {
        for n in [0, 1, 100, 65_536, 65_537, 300_000] {
            let src = sample(n);
            for (wc, rc) in [(1, 1), (7, 1000), (4096, 65_536), (1 << 20, 1 << 20)] {
                if n > 70_000 && wc == 1 {
                    continue; // slow in debug builds, and covered by smaller n
                }
                let frame = encode(&src, wc, 3);
                assert_eq!(decode(&frame, rc).unwrap(), src, "n={n} wc={wc} rc={rc}");
                // A streamed frame is an ordinary frame.
                assert_eq!(content_size(&frame), Ok(n as u64));
                for threads in [1, 4] {
                    let o = Options {
                        threads,
                        ..Options::default()
                    };
                    assert_eq!(decompress(&frame, &o).unwrap(), src);
                }
            }
        }
    }

    #[test]
    fn flush_makes_everything_so_far_readable() {
        let mut e = Encoder::new(Vec::new(), 1);
        let mut d_pos = 0;
        let mut d = None::<Decoder<io::Cursor<Vec<u8>>>>;
        for i in 0..20 {
            let msg = format!("message {i}: {}", "abc".repeat(i));
            e.write_all(msg.as_bytes()).unwrap();
            e.flush().unwrap();
            // Only the bytes sent so far are visible to the receiver.
            let sent = e.get_ref()[d_pos..].to_vec();
            d_pos += sent.len();
            let dec = d.get_or_insert_with(|| Decoder::new(io::Cursor::new(Vec::new())));
            let cur = dec.get_mut();
            let at = cur.position();
            cur.get_mut().extend_from_slice(&sent);
            cur.set_position(at);
            let mut got = vec![0u8; msg.len()];
            dec.read_exact(&mut got).unwrap();
            assert_eq!(got, msg.as_bytes());
        }
        let frame = e.finish().unwrap();
        let all: String = (0..20)
            .map(|i| format!("message {i}: {}", "abc".repeat(i)))
            .collect();
        assert_eq!(
            decompress(&frame, &Options::default()).unwrap(),
            all.as_bytes()
        );
    }

    #[test]
    fn pledged_size_is_stored_and_enforced() {
        let src = sample(100_000);
        let mut e = Encoder::new(Vec::new(), 3).pledged_size(src.len() as u64);
        e.write_all(&src).unwrap();
        let frame = e.finish().unwrap();
        assert_eq!(frame[5] & crate::FLAG_UNKNOWN_SIZE, 0);
        assert_eq!(content_size(&frame), Ok(src.len() as u64));
        let mut d = Decoder::new(&frame[..]);
        let mut out = Vec::new();
        d.read_to_end(&mut out).unwrap();
        assert_eq!(d.content_size(), Some(src.len() as u64));
        assert_eq!(out, src);

        let mut e = Encoder::new(Vec::new(), 3).pledged_size(10);
        assert!(e.write_all(&src[..11]).is_err());
        let mut e = Encoder::new(Vec::new(), 3).pledged_size(10);
        e.write_all(&src[..9]).unwrap();
        assert!(e.finish().is_err());
    }

    /// The header is out after the first write, so what it says must hold.
    #[test]
    fn settings_stay_once_a_frame_has_begun() {
        let src = sample(200_000);
        let mut e = Encoder::new(Vec::new(), 3)
            .block_log(16)
            .pledged_size(200_000);
        e.write_all(&src[..10]).unwrap();
        let mut e = e.block_log(20).checksum(false).pledged_size(10);
        e.write_all(&src[10..]).unwrap();
        assert!(decode(&e.finish().unwrap(), 1000).unwrap() == src);

        // The next frame can have others.
        let mut e = Encoder::new(Vec::new(), 3);
        e.end_frame().unwrap();
        let start = e.get_ref().len();
        let mut e = e.checksum(false).pledged_size(5);
        e.write_all(b"hello").unwrap();
        let out = e.finish().unwrap();
        assert_eq!(content_size(&out[start..]), Ok(5));
        assert_eq!(decode(&out[start..], 9).unwrap(), b"hello");
    }

    /// A frame with a hole in it must not be finished as if all were well.
    #[test]
    fn encoder_stays_broken() {
        /// Fails once, when it has taken `left` bytes.
        struct Fails {
            left: usize,
            failed: bool,
        }
        impl Write for Fails {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.left == 0 && !self.failed {
                    self.failed = true;
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let n = match self.failed {
                    true => data.len(),
                    false => data.len().min(self.left),
                };
                self.left -= n.min(self.left);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let src = sample(100);
        let frame = encode(&src, 100, 3);
        for left in 0..frame.len() {
            let failed = false;
            let mut e = Encoder::new(Fails { left, failed }, 3).block_log(16);
            let first = e.write_all(&src).and_then(|_| e.end_frame());
            assert_eq!(first.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            assert!(e.write(&src).is_err());
            assert!(e.flush().is_err());
            assert!(e.end_frame().is_err());
            assert!(e.finish().is_err());
        }

        // Too few bytes stay too few, but the rest can still come.
        let mut e = Encoder::new(Vec::new(), 3).pledged_size(100);
        e.write_all(&src[..60]).unwrap();
        assert!(e.end_frame().is_err());
        assert!(e.end_frame().is_err());
        e.write_all(&src[60..]).unwrap();
        assert!(decode(&e.finish().unwrap(), 100).unwrap() == src);
    }

    #[test]
    fn reads_one_shot_frames_and_stops_at_the_end() {
        let src = sample(200_000);
        let mut frame = compress(&src, &Options::default());
        frame.extend_from_slice(b"trailer");
        let mut d = Decoder::new(&frame[..]);
        let mut out = Vec::new();
        d.read_to_end(&mut out).unwrap();
        assert_eq!(out, src);
        assert_eq!(d.into_inner(), b"trailer");
    }

    #[test]
    fn refuses_bad_input() {
        let src = sample(150_000);
        let frame = encode(&src, 5000, 3);
        // Cut off anywhere: an error, never a short success.
        for cut in [0, 5, 15, 16, 30, frame.len() / 2, frame.len() - 1] {
            assert!(decode(&frame[..cut], 4096).is_err(), "cut at {cut}");
        }
        // Blocks larger than the receiver allows.
        let big = Encoder::new(Vec::new(), 1).block_log(20);
        let big = {
            let mut e = big;
            e.write_all(&src).unwrap();
            e.finish().unwrap()
        };
        let mut out = Vec::new();
        assert!(
            Decoder::new(&big[..])
                .max_block_log(16)
                .read_to_end(&mut out)
                .is_err()
        );
        // Random damage never panics.
        let mut r = Rng::new(5);
        for _ in 0..3000 {
            let mut bad = frame[..frame.len().min(20_000)].to_vec();
            for _ in 0..1 + r.below(4) {
                let at = r.below(bad.len() as u32) as usize;
                bad[at] = r.next() as u8;
            }
            let _ = decode(&bad, 4096);
        }
    }

    /// After a bad block there is no going on as if it had never been there.
    #[test]
    fn stays_broken() {
        let mut e = Encoder::new(Vec::new(), 3);
        for part in ["first", "second", "third"] {
            e.write_all(part.as_bytes()).unwrap();
            e.flush().unwrap();
        }
        let mut frame = e.finish().unwrap();
        let at = frame.windows(6).position(|w| w == b"second").unwrap();
        frame[at] ^= 1;
        // The decoder copies to a small buffer and decodes to a large one.
        for size in [3, 64] {
            let (mut d, mut buf) = (Decoder::new(&frame[..]), vec![0; size]);
            let mut got: Vec<u8> = Vec::new();
            while let Ok(n) = d.read(&mut buf) {
                got.extend(&buf[..n]);
                assert!(n > 0, "ended well");
            }
            assert_eq!(got, b"first");
            for _ in 0..3 {
                let e = d.read(&mut buf).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            }
            assert!(!d.next_frame());
        }
    }

    #[test]
    fn one_frame_per_message() {
        let mut e = Encoder::new(Vec::new(), 3);
        let msgs: Vec<Vec<u8>> = (0..5).map(|i| sample(1000 * i + 1)).collect();
        for m in &msgs {
            e.write_all(m).unwrap();
            e.end_frame().unwrap();
        }
        let wire = e.finish().unwrap(); // a sixth, empty frame
        let mut d = Decoder::new(&wire[..]);
        for m in msgs.iter().chain([&Vec::new()]) {
            let mut out = Vec::new();
            d.read_to_end(&mut out).unwrap();
            assert_eq!(&out, m);
            assert!(d.next_frame());
        }
        assert!(d.get_ref().is_empty());
    }

    /// A forged 26-byte frame whose lz block claimed a 4 GiB body once made
    /// the decoder allocate all of it before reading. Found by fuzzing.
    #[test]
    fn forged_body_length_allocates_nothing() {
        let forged: &[u8] = &[
            80, 65, 67, 84, 2, 1, 18, 0, 0, 0, 0, 0, 0, 0, 147, 1, 0, 0, 0, 0, 0, 0, 232, 255, 151,
            0,
        ];
        let mut d = Decoder::new(forged).max_block_log(20);
        let err = d.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(d.body.capacity(), 0);
        assert!(decompress(forged, &Options::default()).is_err());
    }

    #[test]
    fn buffers_stop_growing() {
        let src = sample(300_000);
        let mut e = Encoder::new(Vec::new(), 3).block_log(16);
        e.write_all(&src[..70_000]).unwrap();
        let caps = (e.buf.capacity(), e.out.capacity());
        e.write_all(&src[70_000..]).unwrap();
        assert_eq!((e.buf.capacity(), e.out.capacity()), caps);
        let frame = e.finish().unwrap();
        // Two frames on one connection: the second reuses the first's buffers.
        let two = [&frame[..], &frame[..]].concat();
        let mut d = Decoder::new(&two[..]);
        let mut out = Vec::with_capacity(src.len());
        let mut small = [0u8; 100];
        let mut read_frame = |d: &mut Decoder<&[u8]>| {
            out.clear();
            d.read_exact(&mut small).unwrap();
            out.extend_from_slice(&small);
            d.read_to_end(&mut out).unwrap();
            assert_eq!(out, src);
        };
        assert!(!d.next_frame());
        read_frame(&mut d);
        let caps = (d.body.capacity(), d.out.capacity());
        assert!(d.next_frame());
        read_frame(&mut d);
        assert_eq!((d.body.capacity(), d.out.capacity()), caps);
        assert!(d.next_frame());
        assert_eq!(
            d.read(&mut small).map_err(|e| e.kind()),
            Err(io::ErrorKind::UnexpectedEof)
        );
    }

    #[test]
    fn level_10_streams() {
        let src = sample(150_000);
        let frame = encode(&src, 7001, 10);
        let mut out = Vec::new();
        Decoder::new(&frame[..]).read_to_end(&mut out).unwrap();
        assert!(out == src);
        assert!(decompress(&frame, &Options::default()).unwrap() == src);
    }

    /// Blocks that refer to those before them, in any chunking, in frames that
    /// follow each other.
    #[test]
    fn history_round_trips() {
        for level in [1, 2, 5, 8, 9, 10] {
            let src = sample(if level < 8 { 400_000 } else { 90_000 });
            for (log, pledge, chunk) in [(16, false, 3001), (17, true, 100_000), (22, true, 999)] {
                let mut e = Encoder::new(Vec::new(), level).history(log);
                if pledge {
                    e = e.pledged_size(src.len() as u64);
                }
                for c in src.chunks(chunk) {
                    e.write_all(c).unwrap();
                    e.flush().unwrap();
                }
                e.end_frame().unwrap();
                let one = e.get_ref().len();
                for c in src.chunks(chunk) {
                    e.write_all(c).unwrap();
                }
                let frames = e.finish().unwrap();
                let frame = &frames[..one];
                let mut d = Decoder::new(&frames[..]);
                for _ in 0..2 {
                    let mut out = Vec::new();
                    d.read_to_end(&mut out).unwrap();
                    assert!(out == src, "level {level} log {log}");
                    assert!(d.next_frame());
                }
                for threads in [1, 4] {
                    let o = Options {
                        threads,
                        ..Options::default()
                    };
                    assert!(decompress(frame, &o).unwrap() == src);
                }
                // The memory it takes is the receiver's choice.
                let log = if level == 1 { 16 } else { log + log % 2 };
                for (most, ok) in [(log, true), (log - 1, false)] {
                    if most >= MIN_BLOCK_LOG {
                        let mut d = Decoder::new(frame).max_block_log(most);
                        assert_eq!(d.read(&mut [0; 10]).is_ok(), ok);
                    }
                }
                // Less than all of it is an error, not an end.
                let mut d = Decoder::new(&frame[..one - 1]);
                assert!(d.read_to_end(&mut Vec::new()).is_err() || pledge);
            }
        }
    }

    /// What the messages before have taught makes the next ones shorter.
    #[test]
    fn history_helps() {
        let messages: Vec<String> = (0..300)
            .map(|i| {
                let (a, b) = (i * 7919 % 1000, i * 104_729 % 97);
                format!("{{\"id\":{i},\"user\":\"u{a}\",\"ratio\":0.{b},\"state\":\"kept\"}}")
            })
            .collect();
        let size = |level, log| {
            let mut e = Encoder::new(Vec::new(), level).history(log);
            for m in &messages {
                e.write_all(m.as_bytes()).unwrap();
                e.flush().unwrap();
            }
            e.finish().unwrap().len()
        };
        for level in 1..=10 {
            assert!(size(level, 16) * 2 < size(level, 0), "level {level}");
        }
    }
}
