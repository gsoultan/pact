//! pressa-screen compresses a shared screen, losslessly.
//!
//! An [`Encoder`] turns each captured frame into one packet, at once: there
//! is no lookahead and no buffering, so a packet can go on the wire the
//! moment the frame is captured. A [`Decoder`] turns the packets back into
//! the same pixels, exactly. Nothing is lost, so text is as sharp as on the
//! screen it came from.
//!
//! ```
//! use pressa_screen::{Decoder, Encoder, EncoderConfig, Frame, PixelFormat};
//!
//! let (w, h) = (320, 200);
//! let mut pixels = vec![0u8; w * h * 4]; // BGRX, as most capture APIs give it
//! pixels[4 * 1000] = 255;
//! let frame = Frame::new(&pixels, w as u32, h as u32, w * 4, PixelFormat::Bgrx);
//!
//! let mut enc = Encoder::new(EncoderConfig::default());
//! let mut packet = Vec::with_capacity(pressa_screen::max_packet_len(w as u32, h as u32));
//! enc.encode(&frame, &mut packet).unwrap();
//!
//! let mut dec = Decoder::new();
//! dec.decode(&packet).unwrap();
//! assert_eq!(dec.pixels()[4 * 1000 + 2], 255); // RGBA: the blue byte
//! ```
//!
//! # What it does
//!
//! The screen is cut into 64-pixel tiles. For each tile, in order, the
//! encoder sends the cheapest of:
//!
//! 1. **nothing**, when the viewer already shows it (about a tenth of a bit);
//! 2. **a copy** from where it was on the viewer's last frame, when the
//!    content scrolled (any number of pixels, up or down; one or two bits);
//! 3. **a cache hit**, when the viewer was sent this exact tile before, at
//!    any position, and still has it (switching back to a window; a bit
//!    when the hits run in order, about a dozen otherwise);
//! 4. **its pixels**, coded losslessly with an adaptive context model that
//!    learns the screen's glyphs and colours as it goes (see `tile.rs`),
//!    and is never larger than the raw pixels plus a few bytes.
//!
//! With [`EncoderConfig::fast`] the pixels of 4 are coded another way, for
//! when CPU matters more than size, on either side: a row is the viewer's
//! row there, the viewer's row a scroll away, the row above, a row of any
//! tile in the viewer's cache, or pixels, each guessed from its neighbours,
//! of which only the wrong guesses are sent (see `fast.rs`). It is as exact,
//! and takes a third of the time to make and to draw.
//!
//! The encoder keeps 128-bit keyed hashes of rows and tiles, not pixels:
//! about 1 MB for a full HD screen. Both sides keep 2 MB of neighbourhood
//! tables. The decoder also holds the screen (RGBA), the previous screen
//! once a scroll has been drawn, and the tile cache (16 KB a slot).
//!
//! # Allocation
//!
//! Both sides allocate when they start and when the screen size changes,
//! never per frame. Give [`Encoder::encode`] a buffer with
//! [`max_packet_len`] of capacity and it never grows it.
//!
//! # Packets
//!
//! A packet is a flags byte (bit 0: key, bit 1: has copies, bit 2: some come
//! from higher up, bit 3: has a side stream), then for a key packet the
//! version (3), the width and height (u16 little-endian) and the number of
//! cache slots (u16, 0 or a power of two up to 4096), then the range-coded
//! tiles. A side stream comes next, and its length (u32): the fast mode's
//! rows, runs and pixels, in Huffman codes both sides build from what came
//! before. With bit 2 the packet ends with a bit for each column of tiles
//! in which something is copied from higher up: there the decoder has to
//! put what it draws over aside, as it draws from the top down. A
//! key packet resets the decoder and sends every tile;
//! the first packet of a stream is one. The packets after it need the ones
//! before, in order, as on any reliable stream.

#![forbid(unsafe_code)]

mod cache;
mod decoder;
mod encoder;
mod fast;
mod hash;
mod huff;
mod picture;
mod rc;
mod tile;

use std::fmt;

pub use decoder::{DecodeInfo, Decoder};
pub use encoder::{EncodeStats, Encoder, EncoderConfig};

/// The side of the square tiles the screen is cut into.
pub const TILE: u32 = tile::TILE as u32;

/// The widest or tallest screen either side accepts.
pub const MAX_DIMENSION: u32 = 16384;

/// The most pixels a screen may have: a 4K screen four times over.
pub const MAX_PIXELS: u64 = 1 << 25;

/// The most cache slots, each a tile of up to 16 KB on the viewer's side.
pub const MAX_CACHE_TILES: u32 = 4096;

const VERSION: u8 = 3;
const FLAG_KEY: u8 = 1;
const FLAG_COPY: u8 = 2;
/// Some copy, or some shift of the fast mode, is from higher up.
const FLAG_UP: u8 = 4;
/// The packet ends with a side stream of Huffman codes and its length (u32).
const FLAG_SIDE: u8 = 8;
const KEY_HEADER: usize = 7;

/// The largest packet a screen of this size can produce.
pub fn max_packet_len(width: u32, height: u32) -> usize {
    let (w, h) = (width as usize, height as usize);
    let tiles = w.div_ceil(tile::TILE) * h.div_ceil(tile::TILE);
    1 + KEY_HEADER + 24 + tiles * 256 + w * h * 3
}

/// How a frame's pixels are laid out: four bytes each, the fourth unused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Blue, green, red, unused: Windows, X11 and macOS capture.
    Bgrx,
    /// Red, green, blue, unused: what a browser canvas holds.
    Rgbx,
}

/// A rectangle of the screen, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One captured screen.
#[derive(Clone, Copy, Debug)]
pub struct Frame<'a> {
    /// The pixels, top row first.
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// Bytes from the start of one row to the next.
    pub stride: usize,
    pub format: PixelFormat,
    /// Where the screen may have changed since the last frame, when the
    /// capture knows (Desktop Duplication and X Damage do). The encoder then
    /// looks only there. `None` means it could have changed anywhere.
    pub dirty: Option<&'a [Rect]>,
}

impl<'a> Frame<'a> {
    pub fn new(
        data: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        format: PixelFormat,
    ) -> Frame<'a> {
        Frame {
            data,
            width,
            height,
            stride,
            format,
            dirty: None,
        }
    }
}

/// Why a frame could not be encoded or a packet decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The frame's size, stride or buffer do not fit together, or it is
    /// larger than [`MAX_DIMENSION`] or [`MAX_PIXELS`].
    BadFrame,
    /// The configuration asks for something out of range.
    BadConfig,
    /// The packet is not one an encoder wrote, or it was cut short. The
    /// screen may be partly drawn; ask the sender for a key packet.
    Corrupt,
    /// A packet that needs an earlier one came first: wait for a key packet.
    NeedKey,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::BadFrame => "pressa-screen: frame does not fit its size",
            Error::BadConfig => "pressa-screen: configuration out of range",
            Error::Corrupt => "pressa-screen: corrupt packet",
            Error::NeedKey => "pressa-screen: packet needs a key packet first",
        })
    }
}

impl std::error::Error for Error {}

/// Checks a screen size against the limits.
fn check_size(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_DIMENSION
        && height <= MAX_DIMENSION
        && width as u64 * height as u64 <= MAX_PIXELS
}
