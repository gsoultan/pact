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

use crate::huff::Huff;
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
    pub fast: [u16; 2],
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
            fast: [PROB_INIT; 2],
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
    /// The fast coder's guesses: the pixel last seen after a hash of its
    /// neighbourhood.
    ft: Vec<u32>,
    /// The codes of its run lengths and of the pixels it did not guess.
    run: [Huff; 3],
    miss: [Huff; 4],
    /// And of the colours sent whole, as differences in green, then in red
    /// and blue less green's.
    new: [Huff; 3],
    /// The last colours the fast coder sent, by hash.
    fcc: [u32; F_CC],
    /// Second guesses, by three neighbours, learned from pixels the first
    /// got wrong.
    f2: Box<[u32; F_SECOND]>,
    /// The tile being coded, with two pixels of what is around it above and
    /// at the sides: see `F_STRIDE`.
    pub pad: Box<[u32; F_PAD]>,
    /// Encoder only: what each row of the tile repeats (1 the viewer's row
    /// there, 2 the viewer's row at the tile's vertical shift).
    pub hint: [u8; TILE],
}

const F_BITS: u32 = 16;
const F_FLAT: usize = 1 << F_BITS;
const F_CC: usize = 256;
/// The symbols of run lengths, up to a whole tile's 4096.
const RUNS: usize = 27;
/// What a pixel that was not guessed is: the last colour sent of one of the
/// 256 buckets, its left or upper neighbour, a colour sent whole, or the
/// first of a tile's rest sent whole.
const M_LEFT: usize = F_CC;
const M_UP: usize = F_CC + 1;
const M_NEW: usize = F_CC + 2;
const M_REST: usize = F_CC + 3;
const M_SECOND: usize = F_CC + 4;
const M_COUNT: usize = F_CC + 5;
const F_SECOND: usize = 1 << 12;
/// The fast coder's tile buffer: rows of two pixels to the left, the tile
/// and two to the right, below two rows of the pixels above it.
pub(crate) const F_STRIDE: usize = TILE + 4;
pub(crate) const F_PAD: usize = F_STRIDE * (TILE + 2);
/// Where the tile's first pixel is in it.
pub(crate) const F_ORIGIN: usize = 2 * F_STRIDE + 2;

impl Pred {
    pub(crate) fn new() -> Pred {
        Pred {
            t: vec![0; 2 * PRED_SIZE + (1 << CC_BITS)],
            log: Vec::with_capacity(3 * TILE_PX),
            pic: PicWork::new(),
            ft: vec![0; F_FLAT + 1],
            run: [(); 3].map(|_| Huff::new(RUNS)),
            miss: [(); 4].map(|_| Huff::new(M_COUNT)),
            new: [(); 3].map(|_| Huff::new(256)),
            fcc: [0; F_CC],
            f2: Box::new([0; F_SECOND]),
            pad: Box::new([NONE; F_PAD]),
            hint: [0; TILE],
        }
    }

    pub(crate) fn clear(&mut self) {
        self.t.fill(0);
        self.log.clear();
        self.ft.fill(0);
        self.ft[F_FLAT] = NONE;
        self.fcc = [0; F_CC];
        self.f2.fill(0);
        self.run.iter_mut().for_each(Huff::clear);
        self.miss.iter_mut().for_each(Huff::clear);
        self.new.iter_mut().for_each(Huff::clear);
    }

    pub(crate) fn begin(&mut self) {
        self.log.clear();
    }

    pub(crate) fn undo(&mut self) {
        for &(i, v) in self.log.iter().rev() {
            self.t[i as usize] = v;
        }
        self.log.clear();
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
    /// Encoder only: whether the pixels around a tile are as the viewer
    /// shows them, so the fast coder may guess from them.
    pub edges: bool,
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
                // Whether what is around the tile is exact on both sides.
                if c.bit(&mut m.fast[1], s.edges as u32) == 0 {
                    no_edges(&mut pr.pad);
                }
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

/// The symbol of a run length, and the bits sent after it: 0..=7 as they
/// are, then two symbols for each power of two and the bits below.
#[inline(always)]
fn run_code(v: u32) -> (usize, u32, u32) {
    const fn code(v: u32) -> (u8, u8, u8) {
        if v < 8 {
            return (v as u8, 0, 0);
        }
        let top = 31 - v.leading_zeros();
        let k = 8 + 2 * (top - 3) + (v >> (top - 1) & 1);
        (k as u8, (v & ((1 << (top - 1)) - 1)) as u8, top as u8 - 1)
    }
    // Most are short: a table has no branch to mispredict.
    const SHORT: [(u8, u8, u8); 256] = {
        let mut t = [(0, 0, 0); 256];
        let mut v = 0;
        while v < 256 {
            t[v] = code(v as u32);
            v += 1;
        }
        t
    };
    if let Some(&(k, extra, n)) = SHORT.get(v as usize) {
        return (k as usize, extra as u32, n as u32);
    }
    let top = 31 - v.leading_zeros();
    let k = 8 + 2 * (top - 3) + (v >> (top - 1) & 1);
    (k as usize, v & ((1 << (top - 1)) - 1), top - 1)
}

/// Codes a run length: a symbol for the small ones, a symbol for the top
/// bits and the rest as they are for the others.
#[inline(always)]
fn code_run<C: Coder>(c: &mut C, h: &mut Huff, v: u32) -> u32 {
    let (k, ..) = run_code(v);
    let k = c.sym(h, k) as u32;
    if k < 8 {
        return k;
    }
    let (n, half) = ((k - 8) / 2 + 2, (k - 8) & 1);
    (2 | half) << n | c.raw(v, n)
}

#[inline(always)]
fn fcc_slot(p: u32) -> usize {
    (p.wrapping_mul(0x9E37_79B1) >> 24) as usize
}

/// The fast way to code a tile, for when CPU matters more than size.
///
/// First every row says whether it is the viewer's row there, the viewer's
/// row at the tile's vertical shift, the row above, or coded. Then the coded
/// rows' pixels, in order: each is guessed from its neighbours (the same
/// colour as they are, or what followed the same neighbours last time), and
/// all that is sent is how many guesses in a row are right and, after each
/// run, the pixel that was not. So a pixel guessed right, which most are,
/// costs one table lookup and no arithmetic coding.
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
    let Pred {
        ft,
        run: rh,
        miss: mh,
        new: nh,
        fcc,
        f2,
        pad,
        hint,
        ..
    } = pr;
    let ft: &mut [u32; F_FLAT + 1] = match ft.as_mut_slice().try_into() {
        Ok(t) => t,
        Err(_) => return Err(Bad),
    };
    // Row kinds: 1 viewer's row, 2 viewer's row at the shift, 3 row above.
    let mut kinds = *hint;
    let mut ctx = [0usize; 3];
    let mut total = 0;
    for (y, kind) in kinds.iter_mut().enumerate().take(h) {
        let mut k = 0;
        for (j, on) in [prev.is_some(), moved.is_some(), true]
            .into_iter()
            .enumerate()
        {
            if on && k == 0 {
                let bit = c.bit(&mut m.f_row[j][ctx[j]], (*kind as usize == j + 1) as u32);
                ctx[j] = bit as usize;
                if bit == 1 {
                    k = j as u8 + 1;
                }
            }
        }
        *kind = k;
        total += (k == 0) as usize * w;
        if k == 3 && y == 0 && pad[F_ORIGIN - F_STRIDE] == NONE {
            return Err(Bad);
        }
    }
    if total == 0 && C::ENCODER {
        return Ok(());
    }
    rh.iter_mut().for_each(Huff::settle);
    mh.iter_mut().for_each(Huff::settle);
    nh.iter_mut().for_each(Huff::settle);
    let mut left = total;
    // How many more guesses are right (decoder), or were (encoder).
    let mut run = 0usize;
    let mut last = 0usize;
    // Where the side stream was, and whether the rest of the tile is sent as
    // it is: once guessing has cost more than that.
    let start = c.side_len();
    let mut rest = false;
    let mut done = 0;
    // The decoder's current run, as it was sent.
    let mut len = 0;
    if !C::ENCODER && total > 0 {
        run = code_run(c, &mut rh[0], 0) as usize;
        len = run;
    }
    for y in 0..h {
        let o = F_ORIGIN + y * F_STRIDE;
        match kinds[y] {
            0 => {}
            k => {
                if !C::ENCODER {
                    match (k, prev, moved) {
                        (1, Some(r), _) => pad[o..o + w].copy_from_slice(&r[y * w..(y + 1) * w]),
                        (2, _, Some(r)) => {
                            let r = &r[y * w..(y + 1) * w];
                            if r[0] == NONE || r[w - 1] == NONE {
                                return Err(Bad);
                            }
                            pad[o..o + w].copy_from_slice(r)
                        }
                        _ => pad.copy_within(o - F_STRIDE..o - F_STRIDE + w, o),
                    }
                }
                continue;
            }
        }
        // The rows this one is guessed from, and itself.
        let from = o - 2;
        let (above, below) = pad[from - 2 * F_STRIDE..].split_at_mut(2 * F_STRIDE);
        let (uu, u) = above.split_at(F_STRIDE);
        let (Ok(uu), Ok(u), Ok(row)) = (
            <&[u32; F_STRIDE]>::try_from(uu),
            <&[u32; F_STRIDE]>::try_from(u),
            <&mut [u32; F_STRIDE]>::try_from(&mut below[..F_STRIDE]),
        ) else {
            return Err(Bad);
        };
        let w = w.min(TILE);
        if rest {
            for v in &mut row[2..w + 2] {
                *v = c.raw(*v, 24);
            }
            continue;
        }
        if C::ENCODER {
            // Every pixel is known, so first find all that will be guessed
            // wrong, without a branch on any: in flat areas many at a time,
            // elsewhere one by one.
            let mut todo = not_flat(u, row) & (u64::MAX >> (TILE - w));
            let mut wrong = 0u64;
            while todo != 0 {
                let i = todo.trailing_zeros() as usize;
                todo &= todo - 1;
                let x = i + 2;
                let (l, up, ul, ur) = (row[x - 1], u[x], u[x - 1], u[x + 1]);
                let flat = l == up && l == ul && l == ur;
                // A flat neighbourhood has a slot of its own, the last one,
                // that never holds a pixel.
                let slot = if flat {
                    F_FLAT
                } else {
                    fkey(l, up, ul, ur, row[x - 2], uu[x])
                };
                wrong |= ((ft[slot] != row[x]) as u64) << i;
                ft[slot] = if flat { NONE } else { row[x] };
            }
            let mut at = 0;
            while wrong != 0 {
                let i = wrong.trailing_zeros() as usize;
                wrong &= wrong - 1;
                run += i - at;
                at = i + 1;
                let x = i + 2;
                let (l, up) = (row[x - 1], u[x]);
                let flat = l == up && l == u[x - 1] && l == u[x + 1];
                let first = (run == 0) as usize;
                let h = &mut rh[last];
                let (k, extra, n) = run_code(run as u32);
                let (bits, len) = h.code(k);
                h.seen(k);
                let (mut v, mut at_bit) = (bits as u64 | (extra as u64) << len, len + n);
                let p = row[x];
                let slot = fcc_slot(p);
                let mut s = if fcc[slot] == p { slot } else { M_NEW };
                let two = key2(l, up, u[x - 1]);
                s = if p == f2[two] { M_SECOND } else { s };
                s = if p == up { M_UP } else { s };
                s = if p == l { M_LEFT } else { s };
                if c.side_len() - start > 24 * (done + i) + 256 {
                    s = M_REST;
                } else {
                    fcc[slot] = p;
                    f2[two] = p;
                }
                let h = &mut mh[2 * flat as usize + first];
                let (bits, len) = h.code(s);
                h.seen(s);
                v |= (bits as u64) << at_bit;
                at_bit += len;
                c.put(v, at_bit);
                if s == M_NEW {
                    let (mut v, mut n) = (0u64, 0);
                    for (h, d) in nh.iter_mut().zip(color_diff(p, l)) {
                        let (bits, len) = h.code(d as usize);
                        h.seen(d as usize);
                        v |= (bits as u64) << n;
                        n += len;
                    }
                    c.put(v, n);
                }
                if s == M_REST {
                    for &v in &row[x..w + 2] {
                        c.put(v as u64, 24);
                    }
                    rest = true;
                    run = 0;
                    at = w;
                    break;
                }
                last = 1 + first;
                run = 0;
            }
            run += w - at;
            done += w;
            continue;
        }
        for x in 2..w + 2 {
            let (l, up, ul, ur) = (row[x - 1], u[x], u[x - 1], u[x + 1]);
            let flat = l == up && l == ul && l == ur;
            let slot = if flat {
                0
            } else {
                fkey(l, up, ul, ur, row[x - 2], uu[x])
            };
            let guess = if flat { l } else { ft[slot] };
            if rest {
                // The encoder had already learned the whole row.
                row[x] = c.raw(0, 24);
                if !flat {
                    ft[slot] = row[x];
                }
                continue;
            }
            left -= 1;
            if run > 0 {
                row[x] = guess;
                run -= 1;
                continue;
            }
            let ctx = 2 * flat as usize + (len == 0) as usize;
            let Some(v) = code_miss(c, &mut mh[ctx], nh, fcc, &mut f2[key2(l, up, ul)], l, up)?
            else {
                rest = true;
                row[x] = c.raw(0, 24);
                if !flat {
                    ft[slot] = row[x];
                }
                continue;
            };
            row[x] = v;
            if !flat {
                ft[slot] = v;
            }
            if left > 0 {
                last = 1 + (len == 0) as usize;
                run = code_run(c, &mut rh[last], 0) as usize;
                len = run;
            }
        }
    }
    if C::ENCODER {
        if total > 0 && run > 0 {
            code_run(c, &mut rh[last], run as u32);
        }
    } else {
        if run != 0 {
            return Err(Bad);
        }
        if c.overran() {
            return Err(Bad);
        }
        for y in 0..h {
            let o = F_ORIGIN + y * F_STRIDE;
            px[y * w..(y + 1) * w].copy_from_slice(&pad[o..o + w]);
        }
    }
    Ok(())
}

/// Whether half the pixels of a tile's buffer, or more, are not in flat
/// areas, judging by a few rows. Photos are; so is much else.
pub(crate) fn busy(pad: &[u32; F_PAD], w: usize, h: usize) -> bool {
    let (mut n, mut of) = (0, 0);
    for y in (1..h).step_by(8) {
        let at = (y + 1) * F_STRIDE;
        let (u, row) = pad[at..at + 2 * F_STRIDE].split_at(F_STRIDE);
        if let (Ok(u), Ok(row)) = (u.try_into(), row.try_into()) {
            n += (not_flat(u, row) & (u64::MAX >> (TILE - w))).count_ones() as usize;
            of += w;
        }
    }
    n * 2 > of
}

/// A bit for each pixel of `row` that is not the one colour of its left,
/// upper left, upper and upper right neighbours.
#[inline]
fn not_flat(u: &[u32; F_STRIDE], row: &[u32; F_STRIDE]) -> u64 {
    let mut differ = [0u8; TILE];
    for (i, d) in differ.iter_mut().enumerate() {
        let (v, l) = (row[i + 2], row[i + 1]);
        *d = ((v ^ l) | (v ^ u[i + 1]) | (v ^ u[i + 2]) | (v ^ u[i + 3]) != 0) as u8;
    }
    let mut bits = 0;
    for (i, b) in differ.chunks_exact(8).enumerate() {
        let b = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        bits |= (b.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (8 * i);
    }
    bits
}

#[inline(always)]
fn key2(l: u32, u: u32, ul: u32) -> usize {
    let a =
        l.wrapping_mul(0x9E37_79B1) ^ u.wrapping_mul(0x85EB_CA77) ^ ul.wrapping_mul(0xC2B2_AE3D);
    (a.wrapping_mul(0x2545_F491) >> 20) as usize
}

#[inline(always)]
fn fkey(l: u32, u: u32, ul: u32, ur: u32, ll: u32, uu: u32) -> usize {
    let a = (l as u64 | (u as u64) << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let b = (ul as u64 | (ur as u64) << 32).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    let d = (ll as u64 | (uu as u64) << 32).wrapping_mul(0x1656_67B1_9E37_79F9);
    ((a ^ b.rotate_left(21) ^ d.rotate_left(42)) >> (64 - F_BITS)) as usize
}

/// How a colour differs from the one to its left: in green, and in red and
/// blue less that.
#[inline(always)]
fn color_diff(p: u32, l: u32) -> [u8; 3] {
    let d = |sh: u32| ((p >> sh) as u8).wrapping_sub((l >> sh) as u8);
    let g = d(8);
    [g, d(16).wrapping_sub(g), d(0).wrapping_sub(g)]
}

#[inline(always)]
fn color_add([g, r, b]: [u8; 3], l: u32) -> u32 {
    let a = |sh: u32, d: u8| (((l >> sh) as u8).wrapping_add(d) as u32) << sh;
    a(8, g) | a(16, r.wrapping_add(g)) | a(0, b.wrapping_add(g))
}

/// Reads a pixel that was not what it was guessed to be; `None` when the
/// rest of the tile comes as it is, from this pixel on.
#[inline(always)]
fn code_miss<C: Coder>(
    c: &mut C,
    h: &mut Huff,
    nh: &mut [Huff; 3],
    fcc: &mut [u32; F_CC],
    second: &mut u32,
    l: u32,
    u: u32,
) -> Result<Option<u32>, Bad> {
    let v = match c.sym(h, 0) {
        s if s < F_CC => fcc[s],
        M_LEFT => l,
        M_UP => u,
        M_SECOND => *second,
        M_NEW => {
            let mut d = [0u8; 3];
            for (h, d) in nh.iter_mut().zip(&mut d) {
                *d = c.sym(h, 0) as u8;
            }
            color_add(d, l)
        }
        _ => return Ok(None),
    };
    fcc[fcc_slot(v)] = v;
    *second = v;
    if v > 0xFF_FFFF {
        return Err(Bad);
    }
    Ok(Some(v))
}

/// Fills what the fast coder sees around a tile: two rows above it, up to
/// two pixels past its sides, and two pixels to its left on every row, read
/// with `at(x, y, out)`; `NONE` off the screen and to the right, where the
/// tiles are not drawn yet.
pub(crate) fn fill_edges(
    pad: &mut [u32; F_PAD],
    width: usize,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    at: impl Fn(usize, usize, &mut [u32]),
) {
    let (l, r) = (x0.min(2), (width - x0 - w).min(2));
    for (i, row) in pad.chunks_exact_mut(F_STRIDE).take(2).enumerate() {
        row.fill(NONE);
        if y0 + i >= 2 {
            at(x0 - l, y0 + i - 2, &mut row[2 - l..2 + w + r]);
        }
    }
    for (y, row) in pad.chunks_exact_mut(F_STRIDE).skip(2).take(h).enumerate() {
        row[..2].fill(NONE);
        if l > 0 {
            at(x0 - l, y0 + y, &mut row[2 - l..2]);
        }
        row[2 + w..].fill(NONE);
    }
}

fn no_edges(pad: &mut [u32; F_PAD]) {
    pad[..2 * F_STRIDE].fill(NONE);
    for row in pad.chunks_exact_mut(F_STRIDE).skip(2) {
        row[..2].fill(NONE);
    }
}
