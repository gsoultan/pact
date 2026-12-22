use crate::fast::{self, Fast, Spot, Tiles, copy_row, to_bytes, to_pixels};
use crate::rc::{Coder, RcDec, tree};
use crate::tile::{self, MODE_FAST, MODE_PIXELS, MODE_SOLID, Model, Pred, Session, TILE, TILE_PX};
use crate::{
    Error, FLAG_COPY, FLAG_KEY, FLAG_SIDE, FLAG_UP, KEY_HEADER, MAX_CACHE_TILES, VERSION,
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
    /// The tiles this packet changed, as they were before it: kept only in
    /// columns where something is copied from higher up, which the packet
    /// may have drawn over by then.
    prev: Vec<u8>,
    changed: Vec<u8>,
    tiles: Tiles,
    ins: u32,
    model: Box<Model>,
    sess: Session,
    pred: Pred,
    fast: Fast,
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
            tiles: Tiles::default(),
            ins: 0,
            model: Box::new(Model::new()),
            sess: Session::default(),
            pred: Pred::new(),
            fast: Fast::new(),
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
        if flags & !(FLAG_KEY | FLAG_COPY | FLAG_UP | FLAG_SIDE) != 0 {
            return Err(Error::Corrupt);
        }
        let key = flags & FLAG_KEY != 0;
        let has_copy = flags & FLAG_COPY != 0;
        let has_up = flags & FLAG_UP != 0;
        let mut info = DecodeInfo {
            key,
            ..DecodeInfo::default()
        };
        let body = if key {
            if rest.len() < KEY_HEADER || rest[0] != VERSION || has_copy || has_up {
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
        let (body, ups) = if has_up {
            if self.prev.len() != self.fb.len() {
                self.prev = vec![0; self.fb.len()];
            }
            let at = body.len().checked_sub(self.cols.div_ceil(8));
            body.split_at(at.ok_or(Error::Corrupt)?)
        } else {
            (body, &body[..0])
        };
        self.ready = true;

        let n = self.tiles.len() as u32;
        let (body, side) = if flags & FLAG_SIDE != 0 {
            let at = body.len().checked_sub(4).ok_or(Error::Corrupt)?;
            let n = u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
            let from = at.checked_sub(n as usize).ok_or(Error::Corrupt)?;
            (&body[..from], &body[from..at])
        } else {
            (body, &body[..0])
        };
        let mut rc = RcDec::new(body, side);
        // Copies side by side from the same distance, and tiles of one
        // colour, wait to be drawn in one go: whole rows of the screen take
        // far less than tiles of it. Nothing reads them in the meantime:
        // copies are from further down, and a tile guessed from what is
        // around it has them drawn first, as has the next row of tiles.
        let mut wait: Option<(Spot, Plain)> = None;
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
            let copy = ch == 1 && has_copy && rc.bit(&mut m.is_copy[0], 0) == 1;
            if c == 0 {
                draw_plain(&mut self.fb, &mut wait);
            }
            if ch == 0 {
                continue;
            }
            info.changed += 1;
            let (x0, y0) = (c * TILE, ty * TILE);
            let (w, h) = (TILE.min(self.width - x0), TILE.min(self.height - y0));
            let at = Spot {
                x0,
                y0,
                w,
                h,
                width: self.width,
            };
            let up = has_up && ups[c / 8] >> (c % 8) & 1 == 1;
            if up {
                for y in 0..h {
                    let o = at.row(y);
                    copy_row(&mut self.prev[o..o + w * 4], &self.fb[o..o + w * 4]);
                }
            }
            // Copies `n` bytes of the column as they were before the packet,
            // from row `y`. Tiles come from the top down, so unless a shift
            // goes up what it copies is still there.
            let (prev, changed, cols) = (&self.prev, &self.changed, self.cols);
            let copy_old = |fb: &mut [u8], y: usize, to: usize, n: usize| {
                let from = (y * at.width + x0) * 4;
                let t = y / TILE;
                if up && t <= ty && changed[t * cols + c] != 0 {
                    copy_row(&mut fb[to..to + n], &prev[from..from + n]);
                } else {
                    fb.copy_within(from..from + n, to);
                }
            };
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
                if dy == 0 || (dy < 0 && !up) || s0 < 0 || s0 + h as i64 > self.height as i64 {
                    return Err(Error::Corrupt);
                }
                let s0 = s0 as usize;
                if up {
                    for r in 0..h {
                        copy_old(&mut self.fb, s0 + r, at.row(r), w * 4);
                    }
                } else {
                    add_plain(&mut self.fb, &mut wait, at, Plain::From(s0));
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
                self.sess.row_base = (slot + 1) * TILE as u32;
                if !self.tiles.holds(slot as usize, w, h) {
                    return Err(Error::Corrupt);
                }
                self.tiles.draw(slot as usize, &mut self.fb, at);
            } else {
                let mv = if key {
                    None
                } else {
                    tile::code_mv(&mut rc, m, &mut self.sess, None).map_err(|_| Error::Corrupt)?
                };
                let bad = |_| Error::Corrupt;
                let mode = tile::code_mode(&mut rc, m, &self.sess, 0).map_err(bad)?;
                if mode != MODE_SOLID {
                    draw_plain(&mut self.fb, &mut wait);
                }
                let slot = self.ins as usize;
                let keep = match mode {
                    MODE_SOLID => {
                        let v = tile::code_solid(&mut rc, m, &mut self.sess, 0);
                        let v = (v << 8 | 0xFF).to_be_bytes();
                        add_plain(&mut self.fb, &mut wait, at, Plain::Colour(v));
                        false
                    }
                    MODE_FAST => {
                        let (y0, height) = (y0 as i64, self.height as i64);
                        let old = mv.map(|(dx, dy)| {
                            move |fb: &mut [u8], y: usize, to: usize, n: usize| {
                                let y = y0 + y as i64 + dy as i64;
                                let ok = dx == 0 && (up || dy > 0) && (0..height).contains(&y);
                                if ok {
                                    copy_old(fb, y as usize, to, n);
                                }
                                ok
                            }
                        });
                        fast::draw(
                            &mut rc,
                            m,
                            &mut self.sess,
                            &mut self.fast,
                            &mut self.fb,
                            &mut self.tiles,
                            slot,
                            key,
                            at,
                            old,
                        )
                        .map_err(bad)?;
                        true
                    }
                    _ => {
                        let n = w * h;
                        if let (Some(v), MODE_PIXELS) = (mv, mode) {
                            let (fw, fh, fb) = (self.width, self.height, &self.fb);
                            let at = |x: usize, y: usize, out: &mut [u32]| {
                                let o = (y * fw + x) * 4;
                                to_pixels(out, &fb[o..o + out.len() * 4]);
                            };
                            tile::fetch(at, fw, fh, x0, y0, w, h, v, &mut self.moved[..]);
                        }
                        if !key && mode == MODE_PIXELS {
                            for (y, row) in self.old[..n].chunks_exact_mut(w).enumerate() {
                                to_pixels(row, &self.fb[at.row(y)..][..w * 4]);
                            }
                        }
                        let keep = tile::code_tile(
                            &mut rc,
                            m,
                            &mut self.pred,
                            &self.sess,
                            &mut self.px[..],
                            (!key).then_some(&self.old[..n]),
                            mv.map(|_| &self.moved[..n]),
                            w,
                            h,
                            mode,
                        )
                        .map_err(bad)?;
                        for (y, row) in self.px[..n].chunks_exact(w).enumerate() {
                            to_bytes(&mut self.fb[at.row(y)..][..w * 4], row);
                        }
                        if keep && self.tiles.len() > 0 {
                            self.tiles.keep(slot, &self.fb, at);
                        }
                        keep
                    }
                };
                if keep && n > 0 {
                    self.ins = (self.ins + 1) % n;
                    self.sess.row_base = self.sess.row_base.wrapping_add(TILE as u32);
                }
            }
        }
        draw_plain(&mut self.fb, &mut wait);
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
            self.fb = vec![0; w * h * 4];
            self.prev = Vec::new();
            self.changed.clear();
            self.changed.resize(self.cols * self.rows, 0);
        }
        self.tiles.reset(n);
        self.ins = 0;
        *self.model = Model::new();
        self.sess = Session::default();
        self.pred.clear();
        self.fast.clear();
        resized
    }
}

/// What a block of the screen is drawn from in one go: what the screen shows
/// from a row further down on, or one colour.
#[derive(Clone, Copy, PartialEq)]
enum Plain {
    From(usize),
    Colour([u8; 4]),
}

/// Adds a tile to the block that waits, or draws that and starts another.
fn add_plain(fb: &mut [u8], wait: &mut Option<(Spot, Plain)>, at: Spot, what: Plain) {
    match wait {
        Some((block, same)) if *same == what && block.x0 + block.w == at.x0 => block.w += at.w,
        _ => {
            draw_plain(fb, wait);
            *wait = Some((at, what));
        }
    }
}

/// Draws the block that waits, if any.
fn draw_plain(fb: &mut [u8], wait: &mut Option<(Spot, Plain)>) {
    let Some((at, what)) = wait.take() else {
        return;
    };
    let n = at.w * 4;
    for y in 0..at.h {
        let o = at.row(y);
        match what {
            Plain::From(from) => {
                let down = (from - at.y0) * at.width * 4;
                fb.copy_within(o + down..o + down + n, o);
            }
            Plain::Colour(v) => {
                for p in fb[o..o + n].chunks_exact_mut(4) {
                    p.copy_from_slice(&v);
                }
            }
        }
    }
}
