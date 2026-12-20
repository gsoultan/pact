//! Coding one tile's pixels, shared by the encoder and the decoder.
//!
//! Pixels are `0x00RRGGBB`. A tile is coded in one of three modes:
//!
//! - **solid**: one colour (often the same as the last solid tile).
//! - **pixels**: each pixel in turn, as below.
//! - **raw**: 24 bits a pixel, which the encoder falls back to whenever
//!   `pixels` would come out larger, so no tile ever costs more than its
//!   pixels plus a few bytes.
//!
//! In `pixels` mode each pixel is first compared with a short list of
//! guesses, one adaptive bit each, until one is right: its left and upper
//! neighbours, the pixel that followed the same six-pixel and four-pixel
//! neighbourhood the last time either was seen (anywhere, in any earlier
//! tile or frame: this is what learns the glyphs of a font and the icons of
//! a toolbar), then its upper-right and upper-left neighbours. Each guess's
//! bit has a context made of how the neighbours relate, whether the
//! guesses agree and how often the neighbourhood guess was right before.
//! On a screen nearly every pixel is one of the guesses, and costs a small
//! fraction of a bit.
//!
//! A pixel that is none of them is looked up in a colour cache (the last
//! colour of each of 1024 hash buckets, kept across tiles and frames: the
//! anti-aliased shades of text come back all the time) and costs its
//! bucket, or failing that is coded as three residuals of a median
//! prediction in a green-difference colour space, each in a context of how
//! busy its neighbourhood is.
//!
//! Probabilities, neighbourhood tables and the colour cache last as long as
//! the stream (until the next key packet), so each packet starts from what
//! the ones before it learned.

use crate::picture::{PicModel, PicWork, code_picture};
use crate::rc::{Coder, PROB_INIT, tree};

pub(crate) const TILE: usize = 64;
pub(crate) const TILE_PX: usize = TILE * TILE;

pub(crate) const MODE_SOLID: u32 = 0;
/// Lossy, transform coded: see `picture.rs`.
pub(crate) const MODE_PICTURE: u32 = 1;
pub(crate) const MODE_PIXELS: u32 = 2;
pub(crate) const MODE_RAW: u32 = 3;
/// What `code_tile` returns for a raw tile the viewer does not cache.
pub(crate) const MODE_RAW_UNCACHED: u32 = 4;

/// Every adaptive probability of a stream. It lives as long as the stream
/// (until the next key packet), so each packet starts from what the ones
/// before it learned.
#[derive(Clone)]
pub(crate) struct Model {
    pub changed: [u16; 4],
    pub is_copy: [u16; 2],
    pub is_cached: [u16; 2],
    pub dy_same: [u16; 2],
    pub slot_next: [u16; 2],
    pub slot_class: [u16; 16],
    pub mode: [u16; 4],
    pub solid_same: [u16; 2],
    pub raw_keep: [u16; 2],
    pub color: [[u16; 256]; 3],
    pub cc_hit: [u16; 4],
    pub cc_idx: [u16; 1 << CC_BITS],
    pub eq: [[u16; 256]; 6],
    pub mv_has: [u16; 2],
    pub mv_same: [u16; 2],
    pub mv_val: [[u16; 16]; 2],
    pub pic: PicModel,
    pub tc_class: [[u16; 16]; 90],
    pub plain: [u16; 1],
    pub use_old: [u16; 1],
    pub row: [[u16; 4]; 3],
    pub flat: [u16; 12],
    pub tc_mant: [[[u16; 8]; 9]; 3],
    pub fast: [u16; 1],
    pub f_row: [[u16; 2]; 3],
}

impl Model {
    pub(crate) fn new() -> Model {
        Model {
            changed: [PROB_INIT; 4],
            is_copy: [PROB_INIT; 2],
            is_cached: [PROB_INIT; 2],
            dy_same: [PROB_INIT; 2],
            slot_next: [PROB_INIT; 2],
            slot_class: [PROB_INIT; 16],
            mode: [PROB_INIT; 4],
            solid_same: [PROB_INIT; 2],
            raw_keep: [PROB_INIT; 2],
            color: [[PROB_INIT; 256]; 3],
            cc_hit: [PROB_INIT; 4],
            cc_idx: [PROB_INIT; 1 << CC_BITS],
            eq: [[PROB_INIT; 256]; 6],
            mv_has: [PROB_INIT; 2],
            mv_same: [PROB_INIT; 2],
            mv_val: [[PROB_INIT; 16]; 2],
            pic: PicModel::new(),
            tc_class: [[PROB_INIT; 16]; 90],
            plain: [PROB_INIT; 1],
            use_old: [PROB_INIT; 1],
            row: [[PROB_INIT; 4]; 3],
            flat: [PROB_INIT; 12],
            tc_mant: [[[PROB_INIT; 8]; 9]; 3],
            fast: [PROB_INIT; 1],
            f_row: [[PROB_INIT; 2]; 3],
        }
    }
}

const PRED_BITS: u32 = 18;
const PRED_SIZE: usize = 1 << PRED_BITS;
/// The colour cache: the last colour seen of each of 1024 hash buckets.
const CC_BITS: u32 = 10;
const CC_BASE: usize = 2 * PRED_SIZE;

#[inline]
fn cc_slot(p: u32) -> usize {
    (p.wrapping_mul(0x1E35_A7BD) >> (32 - CC_BITS)) as usize
}
/// No pixel: outside the tile or the screen. No real pixel has these bits.
pub(crate) const NONE: u32 = 0xFF00_0000;
const VALID: u32 = 1 << 26;

/// Pixels seen after a neighbourhood, to predict the next pixel after the
/// same neighbourhood: on a screen the same glyphs and icons come back all
/// the time, at any position, and a pixel's neighbours then say what it is.
/// Two tables, one keyed by four neighbours and one by six. Each entry is a
/// colour and, in its top byte, how many times in a row it was right.
pub(crate) struct Pred {
    t: Vec<u32>,
    /// Entries changed since `begin`, to put back on `undo`.
    log: Vec<(u32, u32)>,
    pub pic: Box<PicWork>,
    /// The fast coder's window: the pixels of the last fast tiles, which
    /// both sides keep alike and matches point into.
    hist: Vec<u32>,
    hlen: usize,
    /// The stream position of `hist[0]`, wrapping.
    habs: u32,
    /// Encoder only: where three pixels were last seen, as stream positions.
    htab: Vec<u32>,
    rep: u32,
    /// What `undo` puts back of the above.
    fsave: Option<(usize, u32)>,
    /// Encoder only: what each row of the tile repeats (1 the viewer's row
    /// there, 2 the viewer's row at the tile's vertical shift).
    pub hint: [u8; TILE],
}

/// How many pixels back a fast match reaches at least. The window never
/// holds more than 65536, so a distance fits two bytes.
const F_WIN: usize = 30720;
const F_CAP: usize = 2 * F_WIN + TILE_PX;
const F_HASH_BITS: u32 = 15;

impl Pred {
    pub(crate) fn new() -> Pred {
        Pred {
            t: vec![0; 2 * PRED_SIZE + (1 << CC_BITS)],
            log: Vec::with_capacity(3 * TILE_PX),
            pic: PicWork::new(),
            hist: vec![0; F_CAP],
            hlen: 0,
            habs: 0,
            htab: vec![0; 1 << F_HASH_BITS],
            rep: 1,
            fsave: None,
            hint: [0; TILE],
        }
    }

    pub(crate) fn clear(&mut self) {
        self.t.fill(0);
        self.log.clear();
        self.hlen = 0;
        self.habs = 0;
        self.rep = 1;
        self.fsave = None;
    }

    pub(crate) fn begin(&mut self) {
        self.log.clear();
        self.fsave = None;
    }

    pub(crate) fn undo(&mut self) {
        for &(i, v) in self.log.iter().rev() {
            self.t[i as usize] = v;
        }
        self.log.clear();
        if let Some((hlen, rep)) = self.fsave.take() {
            self.hlen = hlen;
            self.rep = rep;
        }
    }

    /// Makes room in the window for one more tile. Both sides do it before
    /// every tile, so their windows always start at the same pixel.
    fn settle(&mut self) {
        if self.hlen + TILE_PX > F_CAP {
            let shift = self.hlen - F_WIN;
            self.hist.copy_within(shift..self.hlen, 0);
            self.hlen = F_WIN;
            self.habs = self.habs.wrapping_add(shift as u32);
        }
    }

    #[inline]
    fn set(&mut self, i: usize, v: u32, log: bool) {
        if log {
            self.log.push((i as u32, self.t[i]));
        }
        self.t[i] = v;
    }

    #[inline]
    fn learn(&mut self, i: usize, p: u32, log: bool) {
        let old = self.t[i];
        if log {
            self.log.push((i as u32, old));
        }
        let conf = if old & 0xFF_FFFF == p && old != 0 {
            ((old >> 24) + 1).min(3)
        } else {
            0
        };
        self.t[i] = p | conf << 24 | VALID;
    }
}

#[inline]
fn hkey(a: u32, b: u32, c: u32, d: u32, e: u32, f: u32) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let x = (a as u64 | (b as u64) << 32).wrapping_mul(K) ^ (c as u64 | (d as u64) << 32);
    let x = x.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) ^ (e as u64 | (f as u64) << 32);
    x.wrapping_mul(K)
}

/// State a stream carries besides its probabilities.
#[derive(Clone, Copy, Default)]
pub(crate) struct Session {
    pub last_solid: u32,
    pub last_dy: i32,
    pub last_slot: u32,
    /// The quality the encoder codes picture tiles at.
    pub quality: u8,
    /// Whether the encoder means a raw tile to be cached.
    pub raw_keep: bool,
    /// Encoder only: whether the tile being coded looks like a photo.
    pub plain: bool,
    /// The last motion vector sent.
    pub last_mv: (i32, i32),
    /// Encoder only: whether to code pixel tiles the fast way.
    pub fast: bool,
}

/// The tile data was not something an encoder writes.
pub(crate) struct Bad;

fn code_color<C: Coder>(c: &mut C, m: &mut Model, prev: u32, v: u32) -> u32 {
    let mut out = 0;
    for (ch, probs) in m.color.iter_mut().enumerate() {
        let sh = 16 - 8 * ch as u32;
        let p = (prev >> sh) as u8;
        let d = ((v >> sh) as u8).wrapping_sub(p);
        let d = tree(c, probs, 8, d as u32) as u8;
        out |= (p.wrapping_add(d) as u32) << sh;
    }
    out
}

/// Codes a tile in `mode`. In the encoder `px` holds the pixels; in the
/// decoder it is filled in. `prev` is what the viewer showed in the tile
/// before, when it showed anything.
#[allow(clippy::too_many_arguments)]
pub(crate) fn code_tile<C: Coder>(
    c: &mut C,
    m: &mut Model,
    pr: &mut Pred,
    s: &mut Session,
    px: &mut [u32],
    prev: Option<&[u32]>,
    moved: Option<&[u32]>,
    w: usize,
    h: usize,
    mode: u32,
) -> Result<u32, Bad> {
    let px = &mut px[..w * h];
    pr.settle();
    let mode = tree(c, &mut m.mode, 2, mode);
    match mode {
        MODE_SOLID => {
            let same = c.bit(&mut m.solid_same[0], (px[0] == s.last_solid) as u32);
            let v = if same == 1 {
                s.last_solid
            } else {
                code_color(c, m, s.last_solid, px[0])
            };
            s.last_solid = v;
            // The fast encoder has no use for the pixels.
            if !(C::ENCODER && s.fast) {
                px.fill(v);
            }
        }
        MODE_RAW => {
            // Whether the viewer caches it: not when it stands in for a
            // picture tile, which the encoder never counts on being cached.
            let keep = c.bit(&mut m.raw_keep[0], s.raw_keep as u32);
            for p in px.iter_mut() {
                *p = c.direct(*p, 24);
            }
            if keep == 0 {
                return Ok(MODE_RAW_UNCACHED);
            }
        }
        MODE_PIXELS => {
            // A photo: no guessing, each pixel straight from its neighbours.
            if c.bit(&mut m.plain[0], s.plain as u32) == 1 {
                code_plain(c, m, px, w, h)?
            } else if c.bit(&mut m.fast[0], s.fast as u32) == 1 {
                code_fast(c, m, pr, px, prev, moved, w, h)?
            } else {
                // Whether the old pixels are worth guessing from: not when
                // the tile now shows something else altogether.
                let prev = match prev {
                    Some(pv) => {
                        let alike = C::ENCODER
                            && px.iter().zip(pv).filter(|(a, b)| a == b).count() * 8 >= px.len();
                        (c.bit(&mut m.use_old[0], alike as u32) == 1).then_some(pv)
                    }
                    None => None,
                };
                code_pixels(c, m, pr, px, prev, moved, w, h)?
            }
        }
        MODE_PICTURE => code_picture(c, &mut m.pic, &mut pr.pic, px, w, h, s.quality)?,
        _ => return Err(Bad),
    }
    Ok(mode)
}

/// The neighbours of a pixel that are inside the tile.
#[derive(Clone, Copy)]
pub(crate) struct Near {
    l: Option<u32>,
    u: Option<u32>,
    ul: Option<u32>,
    /// The pixel at the tile's motion vector.
    mv: Option<u32>,
}

// The last guess of a pixel has no later guess to tell what it was.
#[allow(unused_assignments)]
#[allow(clippy::too_many_arguments)]
#[inline]
fn code_pixels<C: Coder>(
    c: &mut C,
    m: &mut Model,
    pr: &mut Pred,
    px: &mut [u32],
    prev: Option<&[u32]>,
    moved: Option<&[u32]>,
    w: usize,
    h: usize,
) -> Result<(), Bad> {
    // Only the encoder can be asked to undo a tile.
    let log = C::ENCODER;
    let mut last = 3usize;
    // What the last row was: 0 coded, 1 the old row, 2 the moved row, 3 the
    // row above.
    let mut rsym = 0usize;
    for y in 0..h {
        // A whole row that is what the viewer had there, or had at the
        // motion vector, or has just above, costs one bit.
        let row = y * w..(y + 1) * w;
        let mut sym = 0;
        if let Some(pv) = prev {
            if c.bit(
                &mut m.row[0][rsym],
                (px[row.clone()] == pv[row.clone()]) as u32,
            ) == 1
            {
                px[row.clone()].copy_from_slice(&pv[row.clone()]);
                sym = 1;
            }
        }
        if let (0, Some(mv)) = (sym, moved) {
            let ok = C::ENCODER && px[row.clone()] == mv[row.clone()];
            if c.bit(&mut m.row[1][rsym], ok as u32) == 1 {
                if mv[row.clone()].contains(&NONE) {
                    return Err(Bad);
                }
                px[row.clone()].copy_from_slice(&mv[row.clone()]);
                sym = 2;
            }
        }
        if sym == 0 && y > 0 {
            let (up, cur) = px[(y - 1) * w..(y + 1) * w].split_at_mut(w);
            if c.bit(&mut m.row[2][rsym], (C::ENCODER && up == cur) as u32) == 1 {
                cur.copy_from_slice(up);
                sym = 3;
            }
        }
        rsym = sym;
        if sym != 0 {
            last = 3;
            continue;
        }
        let mut fl = 0usize;
        for x in 0..w {
            let i = y * w + x;
            let get = |ok: bool, j: usize| if ok { px[j] } else { NONE };
            let l = get(x > 0, i.wrapping_sub(1));
            let u = get(y > 0, i.wrapping_sub(w));
            let ul = get(x > 0 && y > 0, i.wrapping_sub(w + 1));
            let ur = get(y > 0 && x + 1 < w, i.wrapping_sub(w).wrapping_add(1));
            // In the middle of one colour the pixel is nearly always that
            // colour again: one bit, and nothing to look up or learn.
            let flat = l != NONE && l == u && l == ul && (ur == l || ur == NONE);
            if flat {
                let tl = prev.is_some_and(|pv| pv[i] == l) as usize;
                let ml = moved.is_some_and(|mv| mv[i] == l) as usize;
                if c.bit(&mut m.flat[tl | ml << 1 | fl << 2], (px[i] == l) as u32) == 1 {
                    px[i] = l;
                    fl = 1;
                    last = 2;
                    continue;
                }
                fl = 2;
            } else {
                fl = 0;
            }
            let ll = get(x > 1, i.wrapping_sub(2));
            let uu = get(y > 1, i.wrapping_sub(2 * w));
            let k4 = (hkey(l, u, ul, ur, 0, 0) >> (64 - PRED_BITS)) as usize;
            let k6 = PRED_SIZE + (hkey(l, u, ul, ur, ll, uu) >> (64 - PRED_BITS)) as usize;
            let (e4, e6) = (pr.t[k4], pr.t[k6]);
            let p4 = if e4 & VALID != 0 {
                e4 & 0xFF_FFFF
            } else {
                NONE
            };
            let p6 = if e6 & VALID != 0 {
                e6 & 0xFF_FFFF
            } else {
                NONE
            };
            let conf = |e: u32| ((e >> 24) & 3) as usize;
            let eq = |a: u32, b: u32| a != NONE && a == b;
            let p = px[i];
            let t = prev.map_or(NONE, |pv| pv[i]);
            let mvp = moved.map_or(NONE, |mv| mv[i]);
            let sure6 = (p6 != NONE && conf(e6) > 0) as usize;
            // The guesses in turn; each one's context is worked out only
            // if the ones before it were wrong.
            let found = 'found: {
                let mut seen = [NONE; 8];
                let mut ns = 0;
                macro_rules! guess {
                    ($k:expr, $v:expr, $ctx:expr) => {{
                        let v: u32 = $v;
                        if v != NONE && !(flat && v == l) && !seen[..ns].contains(&v) {
                            let ctx: usize = $ctx;
                            if c.bit(&mut m.eq[$k][ctx | last << 6], (p == v) as u32) == 1 {
                                last = ($k as usize).min(2);
                                break 'found v;
                            }
                            seen[ns] = v;
                            ns += 1;
                        }
                    }};
                }
                // What the viewer showed at the tile's motion vector, and
                // whether the pixels around it are still what they were.
                guess!(0, mvp, {
                    let mv = moved.unwrap_or(&[]);
                    let same = |ok: bool, j: usize| ok && px[j] == mv[j];
                    same(x > 0, i.wrapping_sub(1)) as usize
                        | (same(y > 0, i.wrapping_sub(w)) as usize) << 1
                        | (same(y > 0 && x + 1 < w, i.wrapping_sub(w).wrapping_add(1)) as usize)
                            << 2
                        | (eq(mvp, t) as usize) << 3
                        | (eq(mvp, l) as usize) << 4
                        | (eq(mvp, u) as usize) << 5
                });
                // What the viewer showed here before.
                guess!(1, t, {
                    let pv = prev.unwrap_or(&[]);
                    let same = |ok: bool, j: usize| ok && px[j] == pv[j];
                    same(x > 0, i.wrapping_sub(1)) as usize
                        | (same(y > 0, i.wrapping_sub(w)) as usize) << 1
                        | (same(y > 0 && x + 1 < w, i.wrapping_sub(w).wrapping_add(1)) as usize)
                            << 2
                        | (eq(t, l) as usize) << 3
                        | (eq(t, u) as usize) << 4
                        | (eq(t, p6) as usize) << 5
                });
                let near = eq(l, u) as usize
                    | (eq(u, ur) as usize) << 1
                    | (eq(l, ul) as usize) << 2
                    | (eq(u, ul) as usize) << 3;
                let nctx = |v: u32| near | (eq(v, p6) as usize) << 4 | sure6 << 5;
                let pctx = |e: u32| conf(e) | (eq(p4, p6) as usize) << 2 | (eq(l, u) as usize) << 3;
                guess!(4, p6, pctx(e6));
                guess!(2, l, nctx(l));
                guess!(3, u, nctx(u));
                guess!(5, p4, pctx(e4));
                NONE
            };
            let v = if found != NONE {
                found
            } else {
                // A colour seen before, anywhere, costs its bucket; any
                // other is predicted from the neighbours.
                let slot = cc_slot(p);
                let known = C::ENCODER && pr.t[CC_BASE + slot] == p | VALID;
                let lctx = (last == 3) as usize | (sure6 << 1);
                last = 3;
                if c.bit(&mut m.cc_hit[lctx], known as u32) == 1 {
                    let slot = tree(c, &mut m.cc_idx, CC_BITS, slot as u32) as usize;
                    let e = pr.t[CC_BASE + slot];
                    if e & VALID == 0 {
                        return Err(Bad);
                    }
                    e & 0xFF_FFFF
                } else {
                    let near = Near {
                        l: (l != NONE).then_some(l),
                        u: (u != NONE).then_some(u),
                        ul: (ul != NONE).then_some(ul),
                        mv: (mvp != NONE).then_some(mvp),
                    };
                    let v = code_true(c, m, near, p)?;
                    pr.set(CC_BASE + cc_slot(v), v | VALID, log);
                    v
                }
            };
            px[i] = v;
            pr.learn(k4, v, log);
            pr.learn(k6, v, log);
        }
    }
    Ok(())
}

#[inline]
fn split(p: u32) -> [u8; 3] {
    let r = (p >> 16) as u8;
    let g = (p >> 8) as u8;
    let b = p as u8;
    // Offset so that small differences either way stay next to each other.
    [
        g,
        r.wrapping_sub(g).wrapping_add(128),
        b.wrapping_sub(g).wrapping_add(128),
    ]
}

#[inline]
fn med(a: u8, b: u8, c: u8) -> u8 {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    if c >= hi {
        lo
    } else if c <= lo {
        hi
    } else {
        (a as i32 + b as i32 - c as i32) as u8
    }
}

#[inline]
fn bucket(a: u32) -> usize {
    match a {
        0 => 0,
        1..=2 => 1,
        3..=6 => 2,
        7..=14 => 3,
        15..=30 => 4,
        31..=62 => 5,
        63..=126 => 6,
        _ => 7,
    }
}

/// Codes one pixel's colour as three residuals.
fn code_true<C: Coder>(c: &mut C, m: &mut Model, n: Near, p: u32) -> Result<u32, Bad> {
    let v = split(p);
    let (l, u, ul) = (n.l.map(split), n.u.map(split), n.ul.map(split));
    let mv = n.mv.map(split);
    let mut out = [0u8; 3];
    let mut gclass = 0usize;
    for ch in 0..3 {
        let (pred, act) = match (l, u, ul) {
            _ if mv.is_some() => (mv.unwrap_or_default()[ch], 9),
            (Some(l), Some(u), Some(ul)) => {
                let d = |a: u8, b: u8| (a as i32 - b as i32).unsigned_abs();
                (
                    med(l[ch], u[ch], ul[ch]),
                    bucket(d(l[ch], ul[ch]) + d(u[ch], ul[ch])),
                )
            }
            (Some(l), _, _) => (l[ch], 8),
            (_, Some(u), _) => (u[ch], 8),
            _ => (0, 8),
        };
        let e = v[ch].wrapping_sub(pred) as i8 as i32;
        let z = if e >= 0 {
            (e * 2) as u32
        } else {
            (-e * 2 - 1) as u32
        };
        let ctx = if ch == 0 {
            act
        } else {
            10 + (ch - 1) * 40 + act * 4 + gclass
        };
        let k = tree(c, &mut m.tc_class[ctx], 4, 32 - z.leading_zeros());
        let z = match k {
            0 => 0,
            1 => 1,
            2..=8 => {
                let probs = &mut m.tc_mant[ch][k as usize];
                let mut x = 0;
                for b in (0..k - 1).rev() {
                    x = (x << 1) | c.bit(&mut probs[b as usize], (z >> b) & 1);
                }
                (1 << (k - 1)) | x
            }
            _ => return Err(Bad),
        };
        if z > 255 {
            return Err(Bad);
        }
        let e = if z & 1 == 0 {
            (z / 2) as i32
        } else {
            -((z as i32 + 1) / 2)
        };
        out[ch] = pred.wrapping_add(e as u8);
        if ch == 0 {
            gclass = match z {
                0 => 0,
                1..=2 => 1,
                3..=8 => 2,
                _ => 3,
            };
        }
    }
    let g = out[0];
    let (r, b) = (
        out[1].wrapping_add(g).wrapping_sub(128),
        out[2].wrapping_add(g).wrapping_sub(128),
    );
    Ok((r as u32) << 16 | (g as u32) << 8 | b as u32)
}

/// Codes a photo-like tile: every pixel as residuals from its neighbours.
fn code_plain<C: Coder>(
    c: &mut C,
    m: &mut Model,
    px: &mut [u32],
    w: usize,
    h: usize,
) -> Result<(), Bad> {
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let near = Near {
                l: (x > 0).then(|| px[i - 1]),
                u: (y > 0).then(|| px[i - w]),
                ul: (x > 0 && y > 0).then(|| px[i - w - 1]),
                mv: None,
            };
            px[i] = code_true(c, m, near, px[i])?;
        }
    }
    Ok(())
}

/// Codes a tile's motion vector: whether it has one, then the vector.
pub(crate) fn code_mv<C: Coder>(
    c: &mut C,
    m: &mut Model,
    s: &mut Session,
    mv: Option<(i32, i32)>,
) -> Result<Option<(i32, i32)>, Bad> {
    if c.bit(&mut m.mv_has[0], mv.is_some() as u32) == 0 {
        return Ok(None);
    }
    let v = mv.unwrap_or((0, 0));
    let v = if c.bit(&mut m.mv_same[0], (v == s.last_mv) as u32) == 1 {
        s.last_mv
    } else {
        let dx = crate::picture::code_value(c, &mut m.mv_val[0], v.0)?;
        let dy = crate::picture::code_value(c, &mut m.mv_val[1], v.1)?;
        (dx, dy)
    };
    if v.0.unsigned_abs() > MAX_MV as u32 || v.1.unsigned_abs() > MAX_MV as u32 || v == (0, 0) {
        return Err(Bad);
    }
    s.last_mv = v;
    Ok(Some(v))
}

/// The farthest a motion vector reaches, in pixels.
pub(crate) const MAX_MV: i32 = 256;

/// Fills `out` with the `w` by `h` block of the screen at `(x0 + dx, y0 +
/// dy)`, read with `at(x, y)`, with `NONE` where it falls outside.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fetch(
    at: impl Fn(usize, usize) -> u32,
    width: usize,
    height: usize,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    mv: (i32, i32),
    out: &mut [u32],
) {
    out[..w * h].fill(NONE);
    // The columns of the block that fall on the screen.
    let c0 = (-(x0 as i64 + mv.0 as i64)).clamp(0, w as i64) as usize;
    let c1 = (width as i64 - (x0 as i64 + mv.0 as i64)).clamp(0, w as i64) as usize;
    for r in 0..h {
        let y = (y0 + r) as i64 + mv.1 as i64;
        if y < 0 || y >= height as i64 {
            continue;
        }
        for col in c0..c1 {
            let x = (x0 as i64 + col as i64 + mv.0 as i64) as usize;
            out[r * w + col] = at(x, y as usize);
        }
    }
}

/// Sends pixels as they are: runs of up to 64, three bytes a pixel.
#[inline]
fn put_literals<C: Coder>(c: &mut C, px: &[u32]) {
    for run in px.chunks(64) {
        c.side((run.len() - 1) as u8);
        for &p in run {
            c.side((p >> 16) as u8);
            c.side((p >> 8) as u8);
            c.side(p as u8);
        }
    }
}

#[inline]
fn hash3(a: u32, b: u32, c: u32) -> usize {
    let x = (a as u64 | (b as u64) << 24 | (c as u64) << 48).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (c as u64 >> 16).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    (x >> (64 - F_HASH_BITS)) as usize
}

/// How many of the `max` pixels from `p` on repeat the ones `off` before.
#[inline]
fn run(hist: &[u32], p: usize, off: usize, max: usize) -> usize {
    let (a, b) = (&hist[p..p + max], &hist[p - off..p - off + max]);
    let mut n = 0;
    while n + 8 <= max && a[n..n + 8] == b[n..n + 8] {
        n += 8;
    }
    while n < max && a[n] == b[n] {
        n += 1;
    }
    n
}

/// The fast way to code a tile, for when CPU matters more than size: a row
/// is the viewer's row there, the viewer's row at the tile's vertical
/// shift, the row above, or pixels; and pixels are runs copied from the
/// pixels before them (in this tile and the fast tiles before it) or
/// colours. Nothing is learned per pixel, which is what the other coder
/// spends its time on.
#[allow(clippy::too_many_arguments)]
fn code_fast<C: Coder>(
    c: &mut C,
    m: &mut Model,
    pr: &mut Pred,
    px: &mut [u32],
    prev: Option<&[u32]>,
    moved: Option<&[u32]>,
    w: usize,
    h: usize,
) -> Result<(), Bad> {
    let b = pr.hlen;
    if pr.fsave.is_none() {
        pr.fsave = Some((b, pr.rep));
    }
    let Pred {
        hist,
        htab,
        rep,
        hint,
        habs,
        ..
    } = pr;
    let hist = &mut hist[..b + w * h];
    if C::ENCODER {
        hist[b..].copy_from_slice(px);
    }
    let mut rctx = [0usize; 3];
    for y in 0..h {
        let r0 = b + y * w;
        let hint = if C::ENCODER { hint[y] } else { 0 };
        if let Some(old) = prev {
            let bit = c.bit(&mut m.f_row[0][rctx[0]], (hint == 1) as u32);
            rctx[0] = bit as usize;
            if bit == 1 {
                if !C::ENCODER {
                    hist[r0..r0 + w].copy_from_slice(&old[y * w..(y + 1) * w]);
                }
                continue;
            }
        }
        if let Some(mv) = moved {
            let bit = c.bit(&mut m.f_row[1][rctx[1]], (hint == 2) as u32);
            rctx[1] = bit as usize;
            if bit == 1 {
                if !C::ENCODER {
                    let row = &mv[y * w..(y + 1) * w];
                    if row[0] == NONE || row[w - 1] == NONE {
                        return Err(Bad);
                    }
                    hist[r0..r0 + w].copy_from_slice(row);
                }
                continue;
            }
        }
        if y > 0 {
            let same = C::ENCODER && hist[r0..r0 + w] == hist[r0 - w..r0];
            let bit = c.bit(&mut m.f_row[2][rctx[2]], same as u32);
            rctx[2] = bit as usize;
            if bit == 1 {
                if !C::ENCODER {
                    hist.copy_within(r0 - w..r0, r0);
                }
                continue;
            }
        }
        if C::ENCODER {
            // Literals wait here until a match or the row's end closes them.
            let (mut x, mut lit) = (0, 0);
            while x < w {
                let p = r0 + x;
                let left = w - x;
                let (mut kind, mut len, mut off) = (0u8, 0usize, 0usize);
                let cur = hist[p];
                let r = *rep as usize;
                if p >= 1 && cur == hist[p - 1] {
                    (kind, len, off) = (1, run(hist, p, 1, left), 1);
                }
                // A good enough run is taken as it is: looking further
                // costs more time than it saves bytes.
                if len < 8 && len < left {
                    if p >= w && cur == hist[p - w] {
                        let n = run(hist, p, w, left);
                        if n > len {
                            (kind, len, off) = (2, n, w);
                        }
                    }
                    if len < 8 && len + 2 < left {
                        if r <= p && cur == hist[p - r] {
                            let n = run(hist, p, r, left);
                            if n >= 3 && n > len + 2 {
                                (kind, len, off) = (3, n, r);
                            }
                        }
                        if len < 8 {
                            let k = hash3(cur, hist[p + 1], hist[p + 2]);
                            let at = htab[k].wrapping_sub(*habs) as usize;
                            htab[k] = habs.wrapping_add(p as u32);
                            if at < p && cur == hist[at] {
                                let n = run(hist, p, p - at, left);
                                if n >= 3 && n > len + 2 {
                                    (kind, len, off) = (3, n, p - at);
                                }
                            }
                        }
                    }
                }
                if len == 0 {
                    lit += 1;
                    x += 1;
                    continue;
                }
                put_literals(c, &hist[p - lit..p]);
                lit = 0;
                c.side(kind << 6 | (len - 1) as u8);
                if kind == 3 {
                    let o = if off == r { 0 } else { off as u16 };
                    c.side(o as u8);
                    c.side((o >> 8) as u8);
                    *rep = off as u32;
                }
                x += len;
            }
            put_literals(c, &hist[r0 + w - lit..r0 + w]);
        } else {
            let mut x = 0;
            while x < w {
                let p = r0 + x;
                let t = c.side(0).ok_or(Bad)?;
                let len = (t & 63) as usize + 1;
                if len > w - x {
                    return Err(Bad);
                }
                let off = match t >> 6 {
                    0 => {
                        for q in &mut hist[p..p + len] {
                            let (b0, b1, b2) = (c.side(0), c.side(0), c.side(0));
                            let (Some(b0), Some(b1), Some(b2)) = (b0, b1, b2) else {
                                return Err(Bad);
                            };
                            *q = (b0 as u32) << 16 | (b1 as u32) << 8 | b2 as u32;
                        }
                        x += len;
                        continue;
                    }
                    1 => 1,
                    2 => w,
                    _ => {
                        let o =
                            c.side(0).ok_or(Bad)? as usize | (c.side(0).ok_or(Bad)? as usize) << 8;
                        if o != 0 {
                            *rep = o as u32;
                        }
                        *rep as usize
                    }
                };
                if off > p {
                    return Err(Bad);
                }
                for j in p..p + len {
                    hist[j] = hist[j - off];
                }
                x += len;
            }
        }
    }
    if !C::ENCODER {
        px.copy_from_slice(&hist[b..]);
    }
    pr.hlen = b + w * h;
    Ok(())
}
