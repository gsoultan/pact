use crate::rc::{Coder, RcDec, tree};
use crate::tile::{self, MODE_PIXELS, MODE_RAW, Model, Pred, Session, TILE, TILE_PX};
use crate::{
    Error, FLAG_COPY, FLAG_KEY, FLAG_OLD, FLAG_SIDE, KEY_HEADER, MAX_CACHE_TILES, VERSION,
    check_size,
};

/// What one packet changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeInfo {
    pub key: bool,
    /// Whether the screen's size changed (always so on the first packet).
    pub resized: bool,
    /// How many tiles were redrawn; [`Decoder::changed_tiles`] says which.
    pub changed: u32,
}

/// Turns packets back into the screen. See the crate documentation.
pub struct Decoder {
    width: usize,
    height: usize,
    cols: usize,
    rows: usize,
    ready: bool,
    /// The screen, RGBA, `width * 4` bytes a row.
    fb: Vec<u8>,
    /// The screen as it was before this packet, kept only while drawing a
    /// packet with copies.
    prev: Vec<u8>,
    changed: Vec<u8>,
    cache: Vec<u32>,
    /// Each slot's tile size, 0 when empty.
    cache_dims: Vec<(u8, u8)>,
    ins: u32,
    model: Box<Model>,
    sess: Session,
    pred: Pred,
    px: Box<[u32; TILE_PX]>,
    old: Box<[u32; TILE_PX]>,
    moved: Box<[u32; TILE_PX]>,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new()
    }
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder {
            width: 0,
            height: 0,
            cols: 0,
            rows: 0,
            ready: false,
            fb: Vec::new(),
            prev: Vec::new(),
            changed: Vec::new(),
            cache: Vec::new(),
            cache_dims: Vec::new(),
            ins: 0,
            model: Box::new(Model::new()),
            sess: Session::default(),
            pred: Pred::new(),
            px: Box::new([0; TILE_PX]),
            old: Box::new([0; TILE_PX]),
            moved: Box::new([0; TILE_PX]),
        }
    }

    pub fn width(&self) -> u32 {
        self.width as u32
    }

    pub fn height(&self) -> u32 {
        self.height as u32
    }

    /// The screen: RGBA, top row first, `width * 4` bytes a row, alpha 255.
    pub fn pixels(&self) -> &[u8] {
        &self.fb
    }

    /// One byte for each tile, row by row, `ceil(width / 64)` a row: 1 where
    /// the last packet redrew the tile, so a viewer can repaint only those.
    pub fn changed_tiles(&self) -> &[u8] {
        &self.changed
    }

    /// Draws one packet. On an error the screen may be partly drawn and the
    /// decoder waits for a key packet.
    pub fn decode(&mut self, packet: &[u8]) -> Result<DecodeInfo, Error> {
        let r = self.decode_inner(packet);
        if r.is_err() {
            self.ready = false;
        }
        r
    }

    fn decode_inner(&mut self, packet: &[u8]) -> Result<DecodeInfo, Error> {
        let (&flags, rest) = packet.split_first().ok_or(Error::Corrupt)?;
        if flags & !(FLAG_KEY | FLAG_COPY | FLAG_OLD | FLAG_SIDE) != 0 {
            return Err(Error::Corrupt);
        }
        let key = flags & FLAG_KEY != 0;
        let has_copy = flags & FLAG_COPY != 0;
        let has_old = flags & FLAG_OLD != 0;
        let mut info = DecodeInfo {
            key,
            ..DecodeInfo::default()
        };
        let body = if key {
            if rest.len() < KEY_HEADER || rest[0] != VERSION || has_copy || has_old {
                return Err(Error::Corrupt);
            }
            let w = u16::from_le_bytes([rest[1], rest[2]]) as u32;
            let h = u16::from_le_bytes([rest[3], rest[4]]) as u32;
            let n = u16::from_le_bytes([rest[5], rest[6]]) as u32;
            if !check_size(w, h) || n > MAX_CACHE_TILES || (n != 0 && !n.is_power_of_two()) {
                return Err(Error::Corrupt);
            }
            info.resized = self.reset(w as usize, h as usize, n as usize);
            &rest[KEY_HEADER..]
        } else {
            if !self.ready {
                return Err(Error::NeedKey);
            }
            rest
        };
        if has_copy || has_old {
            if self.prev.len() != self.fb.len() {
                self.prev = vec![0; self.fb.len()];
            }
            self.prev.copy_from_slice(&self.fb);
        }
        self.ready = true;

        let n = self.cache_dims.len() as u32;
        let (body, side) = if flags & FLAG_SIDE != 0 {
            let at = body.len().checked_sub(4).ok_or(Error::Corrupt)?;
            let n = u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
            let from = at.checked_sub(n as usize).ok_or(Error::Corrupt)?;
            (&body[..from], &body[from..at])
        } else {
            (body, &body[..0])
        };
        let mut rc = RcDec::new(body, side);
        let m = &mut *self.model;
        for i in 0..self.cols * self.rows {
            let (c, ty) = (i % self.cols, i / self.cols);
            let ch = if key {
                1
            } else {
                let ctx = (c > 0 && self.changed[i - 1] != 0) as usize
                    | ((ty > 0 && self.changed[i - self.cols] != 0) as usize) << 1;
                rc.bit(&mut m.changed[ctx], 0)
            };
            self.changed[i] = ch as u8;
            if ch == 0 {
                continue;
            }
            info.changed += 1;
            let (x0, y0) = (c * TILE, ty * TILE);
            let (w, h) = (TILE.min(self.width - x0), TILE.min(self.height - y0));
            let copy = has_copy && rc.bit(&mut m.is_copy[0], 0) == 1;
            let cached = !copy && n > 0 && rc.bit(&mut m.is_cached[0], 0) == 1;
            if copy {
                let dy = if rc.bit(&mut m.dy_same[0], 0) == 1 {
                    self.sess.last_dy
                } else {
                    let z = rc.direct(0, 16) as i32;
                    (z >> 1) ^ -(z & 1)
                };
                self.sess.last_dy = dy;
                let s0 = y0 as i64 + dy as i64;
                if dy == 0 || s0 < 0 || s0 + h as i64 > self.height as i64 {
                    return Err(Error::Corrupt);
                }
                let stride = self.width * 4;
                for r in 0..h {
                    let src = (s0 as usize + r) * stride + x0 * 4;
                    let dst = (y0 + r) * stride + x0 * 4;
                    self.fb[dst..dst + w * 4].copy_from_slice(&self.prev[src..src + w * 4]);
                }
            } else if cached {
                let slot = if rc.bit(&mut m.slot_next[0], 0) == 1 {
                    (self.sess.last_slot + 1) % n
                } else {
                    let k = tree(&mut rc, &mut m.slot_class, 4, 0);
                    let r = match k {
                        0 => 0,
                        1 => 1,
                        _ if k - 1 < 32 - n.leading_zeros() => (1 << (k - 1)) | rc.direct(0, k - 1),
                        _ => return Err(Error::Corrupt),
                    };
                    if r >= n {
                        return Err(Error::Corrupt);
                    }
                    (self.ins + n - 1 - r) % n
                };
                self.sess.last_slot = slot;
                if self.cache_dims[slot as usize] != (w as u8, h as u8) {
                    return Err(Error::Corrupt);
                }
                let base = slot as usize * TILE_PX;
                self.px[..w * h].copy_from_slice(&self.cache[base..base + w * h]);
                put(&mut self.fb, self.width, &self.px[..], x0, y0, w, h);
            } else {
                let mv = if key {
                    None
                } else {
                    tile::code_mv(&mut rc, m, &mut self.sess, None).map_err(|_| Error::Corrupt)?
                };
                if let Some(v) = mv {
                    let (fw, fh) = (self.width, self.height);
                    let fb = if has_old { &self.prev } else { &self.fb };
                    let at = |x: usize, y: usize| {
                        let o = (y * fw + x) * 4;
                        (fb[o] as u32) << 16 | (fb[o + 1] as u32) << 8 | fb[o + 2] as u32
                    };
                    tile::fetch(at, fw, fh, x0, y0, w, h, v, &mut self.moved[..]);
                }
                let prev = if key {
                    None
                } else {
                    take(&self.fb, self.width, &mut self.old[..], x0, y0, w, h);
                    Some(&self.old[..w * h])
                };
                {
                    let (fw, fb) = (self.width, &self.fb);
                    tile::fill_edges(&mut self.pred.pad, fw, x0, y0, w, h, |x, y, out| {
                        take(fb, fw, out, x, y, out.len(), 1)
                    });
                }
                let mode = tile::code_tile(
                    &mut rc,
                    m,
                    &mut self.pred,
                    &mut self.sess,
                    &mut self.px[..],
                    prev,
                    mv.map(|_| &self.moved[..w * h]),
                    w,
                    h,
                    0,
                )
                .map_err(|_| Error::Corrupt)?;
                put(&mut self.fb, self.width, &self.px[..], x0, y0, w, h);
                if (mode == MODE_PIXELS || mode == MODE_RAW) && n > 0 {
                    let slot = self.ins as usize;
                    self.ins = (self.ins + 1) % n;
                    let base = slot * TILE_PX;
                    self.cache[base..base + w * h].copy_from_slice(&self.px[..w * h]);
                    self.cache_dims[slot] = (w as u8, h as u8);
                }
            }
        }
        if rc.overran() {
            return Err(Error::Corrupt);
        }
        Ok(info)
    }

    /// Starts a stream: sizes the screen and the cache, forgets the rest.
    /// Returns whether the size changed.
    fn reset(&mut self, w: usize, h: usize, n: usize) -> bool {
        let resized = w != self.width || h != self.height;
        if resized {
            self.width = w;
            self.height = h;
            self.cols = w.div_ceil(TILE);
            self.rows = h.div_ceil(TILE);
            self.fb.clear();
            self.fb.resize(w * h * 4, 0);
            self.prev = Vec::new();
            self.changed.clear();
            self.changed.resize(self.cols * self.rows, 0);
        }
        if self.cache_dims.len() != n {
            self.cache = vec![0; n * TILE_PX];
            self.cache_dims = vec![(0, 0); n];
        } else {
            self.cache_dims.fill((0, 0));
        }
        self.ins = 0;
        *self.model = Model::new();
        self.sess = Session::default();
        self.pred.clear();
        resized
    }
}

/// Writes a decoded tile to the screen.
fn put(fb: &mut [u8], width: usize, px: &[u32], x0: usize, y0: usize, w: usize, h: usize) {
    let stride = width * 4;
    for r in 0..h {
        let o = (y0 + r) * stride + x0 * 4;
        let row = &mut fb[o..o + w * 4];
        for (d, &p) in row.chunks_exact_mut(4).zip(&px[r * w..(r + 1) * w]) {
            d.copy_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 255]);
        }
    }
}

/// Reads a tile of the screen as it is now.
fn take(fb: &[u8], width: usize, px: &mut [u32], x0: usize, y0: usize, w: usize, h: usize) {
    let stride = width * 4;
    for r in 0..h {
        let o = (y0 + r) * stride + x0 * 4;
        for (d, s) in px[r * w..(r + 1) * w]
            .iter_mut()
            .zip(fb[o..o + w * 4].chunks_exact(4))
        {
            *d = (s[0] as u32) << 16 | (s[1] as u32) << 8 | s[2] as u32;
        }
    }
}
