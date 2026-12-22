//! The fast way to code a tile, for when CPU matters more than size.
//!
//! First every row says whether it is the viewer's row there, the viewer's
//! row at the tile's vertical shift, the row above, a row of some tile in
//! the viewer's cache, or coded. Then come the coded rows' pixels, in order:
//! each is guessed from its neighbours (the same colour as they are, or what
//! followed the same neighbours last time), and all that is sent is how many
//! guesses in a row are right and, after each run, the pixel that was not.
//! So a pixel guessed right, which most are, costs one table lookup and no
//! arithmetic coding.
//!
//! The encoder finds the rows' kinds from their hashes and never touches the
//! pixels of any but the coded ones. The decoder draws straight onto the
//! screen, where the viewer's own rows already are.

use crate::hash::H128;
use crate::huff::Huff;
use crate::rc::{Coder, RcDec, RcEnc};
use crate::tile::{Bad, Model, NONE, Session, TILE};

const F_BITS: u32 = 17;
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
/// And as many again for one with the next pixel of its row not guessed
/// either: after the others comes the run up to the next.
const M_COUNT: usize = F_CC + 5;
const F_SECOND: usize = 1 << 12;
/// The encoder's tile buffer: rows of two pixels to the left, the tile and
/// two to the right, below two rows of the pixels above it.
pub(crate) const F_STRIDE: usize = TILE + 4;
pub(crate) const F_PAD: usize = F_STRIDE * (TILE + 2);
/// Where the tile's first pixel is in it.
pub(crate) const F_ORIGIN: usize = 2 * F_STRIDE + 2;
/// The decoder's row: as above, and room to fill past the end.
const LINE: usize = F_STRIDE + 16;

/// Where a row comes from.
pub(crate) const CODED: u8 = 0;
/// The viewer's row there, and at the tile's vertical shift.
pub(crate) const THERE: u8 = 1;
pub(crate) const SHIFTED: u8 = 2;
pub(crate) const ABOVE: u8 = 3;
/// A row of a tile in the viewer's cache: the one after the last such row,
/// and any other.
pub(crate) const NEXT: u8 = 4;
pub(crate) const SEEN: u8 = 5;
const KINDS: usize = 6;
/// The symbols of how many rows in a row are of a kind, up to 64.
const LENGTHS: usize = 15;

/// What both sides of the fast coder learn as they go.
pub(crate) struct Fast {
    /// The pixel last seen after a hash of its neighbourhood.
    ft: Box<[u32; F_FLAT + 1]>,
    /// The codes of the rows' kinds, each with how many rows it goes for.
    rows: Huff,
    /// The codes of run lengths and of the pixels it did not guess.
    run: [Huff; 3],
    miss: [Huff; 4],
    /// And of the colours sent whole, as differences in green, then in red
    /// and blue less green's.
    new: [Huff; 3],
    /// The last colours sent, by hash; the decoder has the rest for itself.
    fcc: [u32; 2 * F_CC],
    /// Second guesses, by three neighbours, learned from pixels the first
    /// got wrong.
    f2: Box<[u32; F_SECOND]>,
    /// The codes of a photo's pixels, for each class of row: of the three
    /// differences together when all are small, and of each when not.
    photo: [[Huff; 4]; CLASSES],
}

/// The encoder's tile.
pub(crate) struct Work {
    /// Its pixels, and two of what is around it above and at the sides.
    pub pad: Box<[u32; F_PAD]>,
    /// What each row is, and where a `SEEN` one is in the cache.
    pub kind: [u8; TILE],
    pub from: [u32; TILE],
}

impl Work {
    pub(crate) fn new() -> Work {
        Work {
            pad: Box::new([NONE; F_PAD]),
            kind: [0; TILE],
            from: [0; TILE],
        }
    }
}

impl Fast {
    pub(crate) fn new() -> Fast {
        let ft = vec![0; F_FLAT + 1].into_boxed_slice();
        Fast {
            ft: ft.try_into().unwrap_or_else(|_| unreachable!()),
            rows: Huff::new(KINDS * LENGTHS),
            run: [(); 3].map(|_| Huff::new(RUNS)),
            miss: [(); 4].map(|_| Huff::new(2 * M_COUNT)),
            new: [(); 3].map(|_| Huff::new(256)),
            fcc: [0; 2 * F_CC],
            f2: Box::new([0; F_SECOND]),
            photo: [(); CLASSES].map(|_| [NEAR + 1, 256, 256, 256].map(Huff::new)),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.ft.fill(0);
        self.ft[F_FLAT] = NONE;
        self.fcc = [0; 2 * F_CC];
        self.f2.fill(0);
        self.rows.clear();
        self.run.iter_mut().for_each(Huff::clear);
        self.miss.iter_mut().for_each(Huff::clear);
        self.new.iter_mut().for_each(Huff::clear);
        for ([near, far @ ..], size) in self.photo.iter_mut().zip([1, 2, 6, 20]) {
            // Rough, but better than nothing known: a guess at how fast
            // differences get rarer as they get bigger.
            let count = |d: u32| 4096 * size * size / (size + d).pow(3);
            near.clear_to(|s| match s {
                NEAR => 16 * size,
                _ => count(from_near(s).map(size_of).iter().sum()),
            });
            far.iter_mut()
                .for_each(|h| h.clear_to(|s| count(size_of(s as u8))));
        }
    }

    fn settle(&mut self) {
        self.run.iter_mut().for_each(Huff::settle);
        self.miss.iter_mut().for_each(Huff::settle);
        self.new.iter_mut().for_each(Huff::settle);
    }
}

/// Finds rows in the viewer's cache, by hash.
pub(crate) struct RowIndex {
    /// The hash of every row in it, by slot; what is not one never matches.
    rows: Vec<H128>,
    /// Where a row was last, by its hash.
    last: Vec<u32>,
}

const LAST_BITS: u32 = 16;
const NO_ROW: H128 = H128(0, 0);

impl RowIndex {
    pub(crate) fn new(slots: usize) -> RowIndex {
        RowIndex {
            rows: vec![NO_ROW; slots * TILE],
            last: vec![0; if slots > 0 { 1 << LAST_BITS } else { 0 }],
        }
    }

    pub(crate) fn clear(&mut self) {
        self.rows.fill(NO_ROW);
    }

    /// Notes the tile that goes to `slot`. Only full-width ones are found.
    pub(crate) fn insert(&mut self, slot: u32, tile: &[H128], w: usize) {
        let at = slot as usize * TILE;
        let rows = &mut self.rows[at..at + TILE];
        rows.fill(NO_ROW);
        if w < TILE {
            return;
        }
        rows[..tile.len()].copy_from_slice(tile);
        let mut before = NO_ROW;
        for (i, r) in tile.iter().enumerate() {
            if *r != before {
                self.last[r.0 as usize & ((1 << LAST_BITS) - 1)] = (at + i) as u32;
            }
            before = *r;
        }
    }

    /// Where `row` is: at `likely` if it is there, or where it was last.
    /// `ins` is the slot about to be overwritten.
    #[inline]
    fn find(&self, row: H128, likely: u32, ins: u32) -> Option<u32> {
        let last = *self.last.get(row.0 as usize & ((1 << LAST_BITS) - 1))?;
        [likely, last]
            .into_iter()
            .find(|&p| self.rows[p as usize] == row && p / TILE as u32 != ins)
    }

    /// Marks the rows of a tile not known to be the viewer's already that
    /// repeat the one above them or are in the cache. Returns how many are
    /// left to code.
    pub(crate) fn mark(
        &self,
        t: &mut Work,
        rows: &[H128],
        above: Option<H128>,
        w: usize,
        mut base: u32,
        ins: u32,
    ) -> usize {
        let mut before = above;
        let mut coded = 0;
        let all = (self.rows.len() as u32).wrapping_sub(1);
        for (y, row) in rows.iter().enumerate() {
            if t.kind[y] == CODED {
                if before == Some(*row) {
                    t.kind[y] = ABOVE;
                } else if let (true, Some(p)) = (
                    w == TILE,
                    self.find(*row, base.wrapping_add(y as u32) & all, ins),
                ) {
                    t.kind[y] = SEEN;
                    t.from[y] = p;
                    base = p.wrapping_sub(y as u32);
                } else {
                    coded += 1;
                }
            }
            before = Some(*row);
        }
        coded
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

/// Each symbol's shortest run, and how many bits more it has.
const RUN: [(u16, u8); 32] = {
    let mut t = [(0, 0); 32];
    let mut k = 0;
    while k < RUNS {
        t[k] = if k < 8 {
            (k as u16, 0)
        } else {
            let n = (k - 8) / 2 + 2;
            ((2 | (k as u16 & 1)) << n, n as u8)
        };
        k += 1;
    }
    t
};

/// Reads a run length `run_code` coded, from the bits in hand.
#[inline(always)]
fn read_run(c: &mut RcDec, h: &mut Huff) -> usize {
    let (from, n) = RUN[c.take(h) & 31];
    from as usize + c.take_bits(n as u32) as usize
}

#[inline(always)]
fn fcc_slot(p: u32) -> usize {
    (p.wrapping_mul(0x9E37_79B1) >> 24) as usize
}

/// Codes the rows' kinds, and where in the cache those found there are.
fn code_kinds(c: &mut RcEnc, h: &mut Huff, s: &mut Session, t: &Work, rows: usize, all: u32) {
    h.settle();
    let mut y = 0;
    while y < rows {
        let mut kind = t.kind[y];
        if kind == SEEN && t.from[y] == s.row_base.wrapping_add(y as u32) & (all - 1) {
            kind = NEXT;
        }
        let mut n = 1;
        while y + n < rows
            && t.kind[y + n] == t.kind[y]
            && (kind < NEXT || t.from[y + n] == t.from[y + n - 1] + 1)
        {
            n += 1;
        }
        let (k, extra, bits) = run_code(n as u32 - 1);
        c.sym(h, kind as usize * LENGTHS + k);
        c.raw(extra, bits);
        if kind == SEEN {
            c.raw(t.from[y], all.trailing_zeros());
            s.row_base = t.from[y].wrapping_sub(y as u32);
        }
        y += n;
    }
}

/// Reads what `code_kinds` coded: some rows of one kind at a time. Returns
/// the kind and how many.
#[inline(always)]
fn read_kind(c: &mut RcDec, h: &mut Huff, s: &mut Session, y: usize, all: u32) -> (u8, usize) {
    c.refill();
    let k = c.take(h);
    let (mut kind, k) = ((k / LENGTHS) as u8, k % LENGTHS);
    let (from, n) = RUN[k];
    let n = 1 + from as usize + c.take_bits(n as u32) as usize;
    if kind == SEEN {
        let from = c.take_bits(all.max(1).trailing_zeros());
        s.row_base = from.wrapping_sub(y as u32);
        kind = NEXT;
    }
    (kind, n)
}

/// A photo's rows are of four classes, by how far their pixels are from what
/// their neighbours suggest, or are sent as they are.
const CLASSES: usize = 4;
const AS_IT_IS: usize = CLASSES;

/// How many ways three differences of at most 2 each can be, and the symbol
/// for three that are not.
const NEAR: usize = 125;

/// A difference without its sign.
#[inline(always)]
fn size_of(d: u8) -> u32 {
    (d as i8).unsigned_abs() as u32
}

#[inline(always)]
fn to_near([g, r, b]: [u8; 3]) -> usize {
    let [g, r, b] = [g, r, b].map(|d| d.wrapping_add(2) as usize);
    if g.max(r).max(b) < 5 {
        g * 25 + r * 5 + b
    } else {
        NEAR
    }
}

const fn from_near(s: usize) -> [u8; 3] {
    [
        (s as u8 / 25).wrapping_sub(2),
        (s as u8 / 5 % 5).wrapping_sub(2),
        (s as u8 % 5).wrapping_sub(2),
    ]
}

/// The differences of each symbol.
const NEARS: [[u8; 3]; 128] = {
    let mut t = [[0; 3]; 128];
    let mut s = 0;
    while s < NEAR {
        t[s] = from_near(s);
        s += 1;
    }
    t
};

/// A row of a photo: green, and red and blue less green, with the pixel to
/// the left of the first in front.
type Planes = [[u8; TILE + 1]; 3];

/// Puts in front of a row what its first pixel is guessed from: the one
/// above it. The first row, with nothing above, is guessed from the left.
#[inline(always)]
fn photo_edge(up: &mut Planes, row: &mut Planes) {
    for (up, row) in up.iter_mut().zip(row) {
        up[0] = up[1];
        row[0] = up[1];
    }
}

/// The middle one of `l`, `u` and `l + u - ul`.
#[inline(always)]
fn middle(l: u8, u: u8, ul: u8) -> u8 {
    let (l, u, ul) = (l as i16, u as i16, ul as i16);
    (l + u - ul).max(l.min(u)).min(l.max(u)) as u8
}

/// Codes a tile that is a photo, whose pixels are in `px`: nearly none can
/// be guessed exactly, so each is sent as three small differences.
pub(crate) fn code_photo(
    c: &mut RcEnc,
    m: &mut Model,
    fs: &mut Fast,
    px: &[u32],
    w: usize,
    h: usize,
) {
    c.bit(&mut m.fast[1], 1);
    let mut up: Planes = [[0; TILE + 1]; 3];
    let w = w.min(TILE);
    for (y, px) in px.chunks_exact(w).take(h).enumerate() {
        let mut row: Planes = [[0; TILE + 1]; 3];
        for (x, &p) in px.iter().enumerate() {
            let g = (p >> 8) as u8;
            row[0][x + 1] = g;
            row[1][x + 1] = ((p >> 16) as u8).wrapping_sub(g) ^ 0x80;
            row[2][x + 1] = (p as u8).wrapping_sub(g) ^ 0x80;
        }
        photo_edge(&mut up, &mut row);
        let mut diff = [[0u8; TILE]; 3];
        let mut far = 0u32;
        for ((d, row), up) in diff.iter_mut().zip(&row).zip(&up) {
            for x in 0..TILE {
                let guess = if y == 0 {
                    row[x]
                } else {
                    middle(row[x], up[x + 1], up[x])
                };
                d[x] = row[x + 1].wrapping_sub(guess);
            }
            far += d[..w].iter().map(|&d| size_of(d)).sum::<u32>();
        }
        let class = match far / w as u32 {
            0..=2 => 0,
            3..=8 => 1,
            9..=24 => 2,
            _ => 3,
        };
        let codes = &mut fs.photo[class];
        codes.iter_mut().for_each(Huff::settle);
        let [near, far @ ..] = codes;
        let mut out = [(0u64, 0u32); TILE];
        let mut bits = 0;
        for (x, out) in out[..w].iter_mut().enumerate() {
            let d = [diff[0][x], diff[1][x], diff[2][x]];
            let s = to_near(d);
            let (v, mut n) = near.code(s);
            let mut v = v as u64;
            if s == NEAR {
                for (h, d) in far.iter().zip(d) {
                    let (bits, len) = h.code(d as usize);
                    v |= (bits as u64) << n;
                    n += len;
                }
            }
            *out = (v, n);
            bits += n;
        }
        if bits as usize > 24 * w {
            c.raw(AS_IT_IS as u32, 3);
            for &p in px {
                c.raw(p, 24);
            }
        } else {
            c.raw(class as u32, 3);
            for (x, (v, n)) in out[..w].iter().enumerate() {
                c.put(*v, *n);
                let d = [diff[0][x], diff[1][x], diff[2][x]];
                let s = to_near(d);
                near.seen(s);
                if s == NEAR {
                    far.iter_mut().zip(d).for_each(|(h, d)| h.seen(d as usize));
                }
            }
        }
        up = row;
    }
}

/// Reads what `code_photo` coded and draws it on the screen.
fn draw_photo(c: &mut RcDec, fs: &mut Fast, fb: &mut [u8], at: Spot) -> Result<(), Bad> {
    let mut up: Planes = [[0; TILE + 1]; 3];
    let w = at.w.min(TILE);
    for y in 0..at.h {
        let mut row: Planes = [[0; TILE + 1]; 3];
        photo_edge(&mut up, &mut row);
        c.refill();
        let class = c.take_bits(3) as usize;
        let mut px = [0u32; TILE];
        if let Some(codes) = fs.photo.get_mut(class) {
            codes.iter_mut().for_each(Huff::settle);
            let [near, far @ ..] = codes;
            let mut diff = [[0u8; 3]; TILE];
            for d in &mut diff[..w] {
                c.refill();
                let s = c.take(near);
                *d = NEARS[s & 127];
                if s == NEAR {
                    for (h, d) in far.iter_mut().zip(d) {
                        *d = c.take(h) as u8;
                    }
                }
            }
            for x in 0..w {
                for ((row, up), d) in row.iter_mut().zip(&up).zip(diff[x]) {
                    let guess = if y == 0 {
                        row[x]
                    } else {
                        middle(row[x], up[x + 1], up[x])
                    };
                    row[x + 1] = guess.wrapping_add(d);
                }
            }
            for (x, p) in px.iter_mut().enumerate() {
                let g = row[0][x + 1];
                let [r, b] = [row[1][x + 1], row[2][x + 1]].map(|v| (v ^ 0x80).wrapping_add(g));
                *p = (r as u32) << 16 | (g as u32) << 8 | b as u32;
            }
        } else if class == AS_IT_IS {
            for (x, p) in px[..w].iter_mut().enumerate() {
                *p = c.raw(0, 24);
                let g = (*p >> 8) as u8;
                row[0][x + 1] = g;
                row[1][x + 1] = ((*p >> 16) as u8).wrapping_sub(g) ^ 0x80;
                row[2][x + 1] = (*p as u8).wrapping_sub(g) ^ 0x80;
            }
        } else {
            return Err(Bad);
        }
        let o = at.row(y);
        to_bytes(&mut fb[o..o + w * 4], &px[..w]);
        up = row;
    }
    Ok(())
}

/// Codes the tile in `t`, whose rows of kind `CODED`, and the two above
/// each, are in its buffer. `all` is the rows the viewer's cache holds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn code(
    c: &mut RcEnc,
    m: &mut Model,
    s: &mut Session,
    fs: &mut Fast,
    t: &mut Work,
    all: u32,
    w: usize,
    h: usize,
) {
    c.bit(&mut m.fast[1], 0);
    // Whether what is around the tile is exact on both sides.
    if c.bit(&mut m.fast[2], s.edges as u32) == 0 {
        no_edges(&mut t.pad);
    }
    code_kinds(c, &mut fs.rows, s, t, h, all);
    if !t.kind[..h].contains(&CODED) {
        return;
    }
    fs.settle();
    let Fast {
        ft,
        run: rh,
        miss: mh,
        new: nh,
        fcc,
        f2,
        ..
    } = fs;
    let pad = &mut t.pad;
    // How many guesses were right since the last that was not.
    let mut run = 0usize;
    let mut last = 0usize;
    // Where the side stream was, and whether the rest of the tile is sent as
    // it is: once guessing has cost more than that.
    let start = c.side_len();
    let mut rest = false;
    let mut done = 0;
    // Whether the last pixel sent said that the next is too.
    let mut again = false;
    let w = w.min(TILE);
    for y in (0..h).filter(|&y| t.kind[y] == CODED) {
        // The rows this one is guessed from, and itself.
        let from = F_ORIGIN + y * F_STRIDE - 2;
        let (above, below) = pad[from - 2 * F_STRIDE..].split_at_mut(2 * F_STRIDE);
        let (uu, u) = above.split_at(F_STRIDE);
        let (Ok(uu), Ok(u), Ok(row)) = (
            <&[u32; F_STRIDE]>::try_from(uu),
            <&[u32; F_STRIDE]>::try_from(u),
            <&mut [u32; F_STRIDE]>::try_from(&mut below[..F_STRIDE]),
        ) else {
            return;
        };
        if rest {
            for &v in &row[2..w + 2] {
                c.raw(v, 24);
            }
            continue;
        }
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
                fkey(above_key(up, ul, ur, uu[x]), l, row[x - 2])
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
            let (mut v, mut at_bit) = (0u64, 0);
            if !again {
                let h = &mut rh[last];
                let (k, extra, n) = run_code(run as u32);
                let (bits, len) = h.code(k);
                h.seen(k);
                (v, at_bit) = (bits as u64 | (extra as u64) << len, len + n);
            }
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
            again = i + 1 < w && wrong & (2 << i) != 0 && s != M_REST;
            let h = &mut mh[2 * flat as usize + first];
            let s_again = s + if again { M_COUNT } else { 0 };
            let (bits, len) = h.code(s_again);
            h.seen(s_again);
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
    }
    if run > 0 {
        let (k, extra, n) = run_code(run as u32);
        c.sym(&mut rh[last], k);
        c.raw(extra, n);
    }
}

/// Where a tile is on a screen `width` pixels wide.
#[derive(Clone, Copy)]
pub(crate) struct Spot {
    pub x0: usize,
    pub y0: usize,
    pub w: usize,
    pub h: usize,
    pub width: usize,
}

impl Spot {
    /// Where row `y` of the tile starts, in bytes.
    #[inline(always)]
    pub(crate) fn row(&self, y: usize) -> usize {
        ((self.y0 + y) * self.width + self.x0) * 4
    }
}

/// The bytes of a row of a cached tile.
const ROW: usize = TILE * 4;

/// The viewer's cache: tiles' rows as they are on the screen, but a row that
/// repeats the one above is only marked. The rows of all tiles go one after
/// the other round a buffer with room for as many whole tiles as there are
/// slots, so a tile's are there until its slot is filled again, and no more
/// memory is touched than it takes.
#[derive(Default)]
pub(crate) struct Tiles {
    px: Vec<u8>,
    /// Each slot's repeated rows, a bit each, and its size, 0 when empty.
    same: Vec<u64>,
    dims: Vec<(u8, u8)>,
    /// The first row of each, and where the next one goes.
    first: Vec<u32>,
    next: u32,
}

impl Tiles {
    /// Empties the cache and gives it `n` slots.
    pub(crate) fn reset(&mut self, n: usize) {
        if self.dims.len() != n {
            self.px = vec![0; n * TILE * ROW];
            self.same = vec![0; n];
            self.dims = vec![(0, 0); n];
            self.first = vec![0; n];
        }
        self.next = 0;
        self.dims.fill((0, 0));
    }

    pub(crate) fn len(&self) -> usize {
        self.dims.len()
    }

    pub(crate) fn holds(&self, slot: usize, w: usize, h: usize) -> bool {
        self.dims[slot] == (w as u8, h as u8)
    }

    /// Draws a cached tile.
    pub(crate) fn draw(&self, slot: usize, fb: &mut [u8], at: Spot) {
        let same = self.same[slot];
        let mut nth = 0;
        let n = at.w * 4;
        for y in 0..at.h {
            let o = at.row(y);
            if same >> y & 1 == 1 {
                repeat_row(fb, o - at.width * 4, o, n);
            } else {
                let from = self.place(self.first[slot], nth);
                copy_row(&mut fb[o..o + n], &self.px[from..from + n]);
                nth += 1;
            }
        }
    }

    /// Keeps the tile that is on the screen.
    pub(crate) fn keep(&mut self, slot: usize, fb: &[u8], at: Spot) {
        for y in 0..at.h {
            self.keep_row(y, &fb[at.row(y)..][..at.w * 4]);
        }
        self.done(slot, 0, at);
    }

    /// Where the `nth` row after `first` is.
    #[inline(always)]
    fn place(&self, first: u32, nth: usize) -> usize {
        // There are a power of two of slots, and so of rows.
        ((first as usize + nth) & (self.dims.len() * TILE - 1)) * ROW
    }

    /// Keeps the `nth` row of a tile, which is `done` once all are.
    #[inline(always)]
    fn keep_row(&mut self, nth: usize, row: &[u8]) {
        let o = self.place(self.next, nth);
        copy_row(&mut self.px[o..o + row.len()], row);
    }

    fn done(&mut self, slot: usize, same: u64, at: Spot) {
        self.same[slot] = same;
        self.dims[slot] = (at.w as u8, at.h as u8);
        self.first[slot] = self.next;
        let kept = at.h as u32 - same.count_ones();
        self.next = (self.place(self.next, kept as usize) / ROW) as u32;
    }

    /// The row at `from`, of a full-width tile.
    fn row(&self, from: usize) -> Option<&[u8]> {
        let (slot, y) = (from / TILE, from % TILE);
        let (w, h) = *self.dims.get(slot)?;
        if w as usize != TILE || y >= h as usize {
            return None;
        }
        // It is the last kept up to there; the first always is.
        let kept = (!self.same[slot] | 1) & (u64::MAX >> (TILE - 1 - y));
        let nth = kept.count_ones() as usize - 1;
        self.px.get(self.place(self.first[slot], nth)..)?.get(..ROW)
    }
}

/// Copies a row; nearly all are of a full tile, which takes no call.
#[inline(always)]
pub(crate) fn copy_row(to: &mut [u8], from: &[u8]) {
    match (
        <&mut [u8; ROW]>::try_from(&mut *to),
        <&[u8; ROW]>::try_from(from),
    ) {
        (Ok(to), Ok(from)) => *to = *from,
        _ => to.copy_from_slice(from),
    }
}

/// Copies `n` bytes of the screen from `from` to `to`, a row or more after.
#[inline(always)]
fn repeat_row(fb: &mut [u8], from: usize, to: usize, n: usize) {
    let (above, below) = fb.split_at_mut(to);
    copy_row(&mut below[..n], &above[from..from + n]);
}

/// Reads a tile and draws it on the screen. `old(fb, y, to, n)` copies the
/// viewer's `n` bytes of the tile's row `y` at its shift to `to`; `slot`
/// is where in the cache the tile goes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw(
    c: &mut RcDec,
    m: &mut Model,
    s: &mut Session,
    fs: &mut Fast,
    fb: &mut [u8],
    tiles: &mut Tiles,
    slot: usize,
    key: bool,
    at: Spot,
    old: Option<impl Fn(&mut [u8], usize, usize, usize) -> bool>,
) -> Result<(), Bad> {
    if c.bit(&mut m.fast[1], 0) == 1 {
        draw_photo(c, fs, fb, at)?;
        if tiles.len() > 0 {
            tiles.keep(slot, fb, at);
        }
        return if c.overran() { Err(Bad) } else { Ok(()) };
    }
    let edges = c.bit(&mut m.fast[2], 0) == 1;
    let (w, h, stride) = (at.w.min(TILE), at.h.min(TILE), at.width * 4);
    let all = (tiles.len() * TILE) as u32;
    let mut kind = [CODED; TILE];
    // Where each row is, counted from its own place.
    let mut base = [0u32; TILE];
    fs.rows.settle();
    let (mut y, mut coded) = (0, 0);
    while y < h {
        let (k, n) = read_kind(c, &mut fs.rows, s, y, all);
        let (Some(kinds), Some(bases)) = (kind.get_mut(y..y + n), base.get_mut(y..y + n)) else {
            return Err(Bad);
        };
        kinds.fill(k);
        bases.fill(s.row_base);
        coded += if k == CODED { n } else { 0 };
        y += n;
    }
    if y > h
        || kind[0] == ABOVE && !(edges && at.y0 > 0)
        || key && kind.contains(&THERE)
        || w != TILE && kind.contains(&NEXT)
    {
        return Err(Bad);
    }
    let mut left = coded * w;
    // How many more guesses are right, and how many were as it was sent.
    let (mut run, mut len) = (0, 0);
    let mut rest = false;
    if coded > 0 {
        fs.settle();
        c.refill();
        run = read_run(c, &mut fs.run[0]);
        len = run;
    }
    // The last three rows, and which of the tile's the last two are.
    let mut lines = [[NONE; LINE]; 3];
    let [mut uu, mut u, mut row] = lines.each_mut();
    let (mut have_uu, mut have_u) = (usize::MAX, usize::MAX);
    let (mut same, mut kept) = (0u64, 0);
    let n = w * 4;
    for y in 0..h {
        let o = at.row(y);
        match kind[y] {
            CODED => {
                if have_u != y {
                    load_line(u, fb, at, y, 1, edges);
                }
                if have_uu != y {
                    load_line(uu, fb, at, y, 2, edges);
                }
                row[..2].fill(NONE);
                if edges && at.x0 > 0 {
                    to_pixels(&mut row[..2], &fb[o - 8..o]);
                }
                if rest {
                    for v in &mut row[2..w + 2] {
                        *v = c.raw(0, 24);
                    }
                } else {
                    rest = read_row(c, fs, uu, u, row, w, &mut left, &mut run, &mut len)?;
                }
                row[w + 2..w + 4].fill(NONE);
                to_bytes(&mut fb[o..o + n], &row[2..w + 2]);
                (uu, u, row) = (u, row, uu);
                (have_uu, have_u) = (y + 1, y + 1);
                // `u` is right for the next row, `uu` for it too.
            }
            THERE => {}
            SHIFTED => {
                if !old.as_ref().is_some_and(|f| f(fb, y, o, n)) {
                    return Err(Bad);
                }
            }
            ABOVE => repeat_row(fb, o - stride, o, n),
            _ => {
                let from = base[y].wrapping_add(y as u32) & all.wrapping_sub(1);
                copy_row(&mut fb[o..o + n], tiles.row(from as usize).ok_or(Bad)?);
            }
        }
        if all > 0 {
            if kind[y] == ABOVE && y > 0 {
                same |= 1 << y;
            } else {
                tiles.keep_row(kept, &fb[o..o + n]);
                kept += 1;
            }
        }
    }
    if all > 0 {
        tiles.done(slot, same, at);
    }
    if run != 0 || c.overran() {
        return Err(Bad);
    }
    Ok(())
}

/// Loads the row `up` above the tile's row `y` as the fast coder sees it.
fn load_line(to: &mut [u32; LINE], fb: &[u8], at: Spot, y: usize, up: usize, edges: bool) {
    to.fill(NONE);
    let l = if edges { at.x0.min(2) } else { 0 };
    let r = if y >= up {
        // To the right of the tile nothing is drawn yet.
        0
    } else if edges && at.y0 > 0 {
        (at.width - at.x0 - at.w).min(2)
    } else {
        return;
    };
    let o = at.row(y) - up * at.width * 4;
    to_pixels(
        &mut to[2 - l..2 + at.w + r],
        &fb[o - l * 4..o + (at.w + r) * 4],
    );
}

/// Screen bytes, R, G, B, A, to `0x00RRGGBB`, and back.
#[inline]
pub(crate) fn to_pixels(to: &mut [u32], from: &[u8]) {
    for (d, s) in to.iter_mut().zip(from.chunks_exact(4)) {
        *d = u32::from_be_bytes([s[0], s[1], s[2], s[3]]) >> 8;
    }
}

#[inline]
pub(crate) fn to_bytes(to: &mut [u8], from: &[u32]) {
    for (d, &v) in to.chunks_exact_mut(4).zip(from) {
        d.copy_from_slice(&(v << 8 | 0xFF).to_be_bytes());
    }
}

/// Reads the pixels of a coded row. Returns whether the rest of the tile is
/// sent as it is.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn read_row(
    c: &mut RcDec,
    fs: &mut Fast,
    uu: &[u32; LINE],
    u: &[u32; LINE],
    row: &mut [u32; LINE],
    w: usize,
    left: &mut usize,
    run: &mut usize,
    len: &mut usize,
) -> Result<bool, Bad> {
    // Where a pixel has the one colour above it and on either side of that:
    // when the pixel to its left is of that colour too, so is the guess, and
    // as long as this goes on there is nothing to look up.
    let flat_above = flat_above(u);
    let key = |row: &[u32; LINE], x: usize| {
        let above = above_key(u[x], u[x - 1], u[x + 1], uu[x]);
        fkey(above, row[x - 1], row[x - 2])
    };
    let end = w + 2;
    let mut x = 2;
    while x < end {
        let (l, up) = (row[x - 1], u[x]);
        let flats = flat_above >> (x - 2);
        let flat = l == up && flats & 1 == 1;
        if *run > 0 {
            let n = if !flat {
                row[x] = fs.ft[key(row, x)];
                1
            } else {
                let n = (flats.trailing_ones() as usize).min(*run).min(end - x);
                for block in 0..n.div_ceil(16) {
                    row[x + block * 16..][..16].fill(l);
                }
                n
            };
            *run -= n;
            *left -= n;
            x += n;
            continue;
        }
        *left -= 1;
        let ul = u[x - 1];
        let slot = if flat { F_FLAT } else { key(row, x) };
        let first = (*len == 0) as usize;
        // The symbols that name a pixel nearby have places after the
        // colours: which one it is, is anyone's guess, so no branch on it.
        let two = key2(l, up, ul);
        fs.fcc[M_LEFT] = l;
        fs.fcc[M_UP] = up;
        fs.fcc[M_SECOND] = fs.f2[two];
        // Enough for the symbol, and for the run after it.
        c.refill();
        let s = c.take(&mut fs.miss[2 * flat as usize + first]);
        let again = s >= M_COUNT;
        let v = match if again { s - M_COUNT } else { s } {
            M_NEW => {
                let mut d = [0u8; 3];
                c.refill();
                for (h, d) in fs.new.iter_mut().zip(&mut d) {
                    *d = c.take(h) as u8;
                }
                c.refill();
                color_add(d, l)
            }
            s if s != M_REST => fs.fcc[s & 511],
            _ => {
                // The encoder has learned the whole row by now.
                for x in x..end {
                    let (l, up, ul, ur) = (row[x - 1], u[x], u[x - 1], u[x + 1]);
                    let v = c.raw(0, 24);
                    row[x] = v;
                    if !(l == up && l == ul && l == ur) {
                        fs.ft[key(row, x)] = v;
                    }
                }
                return Ok(true);
            }
        };
        if v > 0xFF_FFFF {
            return Err(Bad);
        }
        fs.fcc[fcc_slot(v)] = v;
        fs.f2[two] = v;
        fs.ft[slot] = if flat { NONE } else { v };
        row[x] = v;
        x += 1;
        if again {
            *len = 0;
        } else if *left > 0 {
            *run = read_run(c, &mut fs.run[1 + first]);
            *len = *run;
        }
    }
    Ok(false)
}

/// A bit for each pixel with one colour above, upper left and upper right.
#[inline]
fn flat_above(u: &[u32; LINE]) -> u64 {
    let mut same = [0u8; TILE];
    for (i, d) in same.iter_mut().enumerate() {
        *d = ((u[i + 2] ^ u[i + 1]) | (u[i + 2] ^ u[i + 3]) == 0) as u8;
    }
    pack(&same)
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
    pack(&differ)
}

/// Eight 0s and 1s to a byte.
#[inline(always)]
fn pack(from: &[u8; TILE]) -> u64 {
    let mut bits = 0;
    for (i, b) in from.chunks_exact(8).enumerate() {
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

/// Where the guess for a pixel is: a hash of four pixels above it, which
/// the decoder has before it needs them, and then of the two to its left.
#[inline(always)]
fn above_key(u: u32, ul: u32, ur: u32, uu: u32) -> u64 {
    let a = (u as u64 | (uu as u64) << 32).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    let b = (ul as u64 | (ur as u64) << 32).wrapping_mul(0x1656_67B1_9E37_79F9);
    a ^ b.rotate_left(29)
}

#[inline(always)]
fn fkey(above: u64, l: u32, ll: u32) -> usize {
    let a = (l as u64 | (ll as u64) << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((above ^ a) >> (64 - F_BITS)) as usize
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
