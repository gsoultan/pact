use crate::cache::CacheIndex;
use crate::hash::{H128, Key};
use crate::rc::{Coder, RcEnc, tree};
use crate::tile::{self, MODE_PIXELS, MODE_RAW, MODE_SOLID, Model, Pred, Session, TILE, TILE_PX};
use crate::{Error, FLAG_COPY, FLAG_KEY, Frame, MAX_CACHE_TILES, PixelFormat, VERSION, check_size};

/// How an [`Encoder`] works.
#[derive(Clone, Copy, Debug)]
pub struct EncoderConfig {
    /// How many tiles the viewer keeps to be reused: 0, or a power of two
    /// up to [`MAX_CACHE_TILES`]. Each costs the viewer 16 KB and the
    /// encoder 17 bytes. The default, 2048, is 32 MB on the viewer's side: enough for three or four full HD windows to come back from it.
    pub cache_tiles: u32,
    /// Whether to look for content that scrolled.
    pub scroll: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        EncoderConfig {
            cache_tiles: 2048,
            scroll: true,
        }
    }
}

/// What one packet carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodeStats {
    pub key: bool,
    /// Tiles sent as pixels, of which `solid` were one colour.
    pub literal: u32,
    pub solid: u32,
    /// Tiles the viewer took from its cache.
    pub cached: u32,
    /// Tiles copied from where they were before a scroll.
    pub copied: u32,
    /// Tiles left as they were.
    pub unchanged: u32,
    pub bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Skip,
    Literal { solid: bool },
    Copy { dy: i32 },
    Cached { slot: u32 },
}

/// Turns frames into packets. See the crate documentation.
pub struct Encoder {
    cfg: EncoderConfig,
    key: Key,
    width: usize,
    height: usize,
    cols: usize,
    rows: usize,
    format: PixelFormat,
    need_key: bool,
    /// Row hashes by column of tiles: `[col * height + y]`.
    rows_cur: Vec<H128>,
    rows_prev: Vec<H128>,
    tiles_cur: Vec<H128>,
    /// What the viewer shows in each tile.
    shown: Vec<H128>,
    look: Vec<bool>,
    actions: Vec<Action>,
    changed: Vec<bool>,
    col_dy: Vec<[i32; 2]>,
    cache: CacheIndex,
    model: Box<Model>,
    snap: Box<Model>,
    sess: Session,
    pred: Pred,
    px: Box<[u32; TILE_PX]>,
}

impl Encoder {
    /// A new encoder. Its first packet is a key packet.
    ///
    /// # Panics
    ///
    /// If `cfg.cache_tiles` is not 0 or a power of two up to
    /// [`MAX_CACHE_TILES`]; [`Encoder::try_new`] reports it instead.
    pub fn new(cfg: EncoderConfig) -> Encoder {
        match Encoder::try_new(cfg) {
            Ok(e) => e,
            Err(_) => panic!(
                "pact-screen: cache_tiles must be 0 or a power of two up to {MAX_CACHE_TILES}"
            ),
        }
    }

    pub fn try_new(cfg: EncoderConfig) -> Result<Encoder, Error> {
        let n = cfg.cache_tiles;
        if n > MAX_CACHE_TILES || (n != 0 && !n.is_power_of_two()) {
            return Err(Error::BadConfig);
        }
        Ok(Encoder {
            cfg,
            key: Key::random(),
            width: 0,
            height: 0,
            cols: 0,
            rows: 0,
            format: PixelFormat::Bgrx,
            need_key: true,
            rows_cur: Vec::new(),
            rows_prev: Vec::new(),
            tiles_cur: Vec::new(),
            shown: Vec::new(),
            look: Vec::new(),
            actions: Vec::new(),
            changed: Vec::new(),
            col_dy: Vec::new(),
            cache: CacheIndex::new(n as usize),
            model: Box::new(Model::new()),
            snap: Box::new(Model::new()),
            sess: Session::default(),
            pred: Pred::new(),
            px: Box::new([0; TILE_PX]),
        })
    }

    /// Makes the next packet a key packet: for a viewer that joined late,
    /// lost its state, or seeks in a recording.
    pub fn request_key(&mut self) {
        self.need_key = true;
    }

    fn resize(&mut self, w: usize, h: usize) {
        self.width = w;
        self.height = h;
        self.cols = w.div_ceil(TILE);
        self.rows = h.div_ceil(TILE);
        let tiles = self.cols * self.rows;
        let all = self.cols * h;
        for v in [&mut self.rows_cur, &mut self.rows_prev] {
            v.clear();
            v.resize(all, H128::default());
        }
        for v in [&mut self.tiles_cur, &mut self.shown] {
            v.clear();
            v.resize(tiles, H128::default());
        }
        self.look.clear();
        self.look.resize(tiles, true);
        self.actions.clear();
        self.actions.resize(tiles, Action::Skip);
        self.changed.clear();
        self.changed.resize(tiles, false);
        self.col_dy.clear();
        self.col_dy.resize(self.cols, [0; 2]);
    }

    /// Encodes one frame into `out`, replacing what it held.
    pub fn encode(&mut self, f: &Frame, out: &mut Vec<u8>) -> Result<EncodeStats, Error> {
        if !check_size(f.width, f.height) {
            return Err(Error::BadFrame);
        }
        let (w, h) = (f.width as usize, f.height as usize);
        let need = w.checked_mul(4).ok_or(Error::BadFrame)?;
        if f.stride < need || f.data.len() < f.stride * (h - 1) + need {
            return Err(Error::BadFrame);
        }
        if w != self.width || h != self.height {
            self.resize(w, h);
            self.need_key = true;
        }
        if f.format != self.format {
            self.format = f.format;
            self.need_key = true;
        }
        let key = self.need_key;
        self.hash_frame(f, key);
        let has_copy = self.decide(f, key);

        out.clear();
        out.push(if key { FLAG_KEY } else { 0 } | if has_copy { FLAG_COPY } else { 0 });
        if key {
            out.push(VERSION);
            out.extend_from_slice(&(w as u16).to_le_bytes());
            out.extend_from_slice(&(h as u16).to_le_bytes());
            out.extend_from_slice(&(self.cache.len() as u16).to_le_bytes());
        }
        let mut stats = EncodeStats {
            key,
            ..EncodeStats::default()
        };
        self.code(f, key, has_copy, out, &mut stats);
        stats.bytes = out.len();

        std::mem::swap(&mut self.rows_cur, &mut self.rows_prev);
        self.shown.copy_from_slice(&self.tiles_cur);
        self.need_key = false;
        Ok(stats)
    }

    /// Hashes every row of every column of tiles that may have changed, and
    /// every tile from its rows.
    fn hash_frame(&mut self, f: &Frame, key: bool) {
        let (w, h, cols) = (self.width, self.height, self.cols);
        match (key, f.dirty) {
            (false, Some(dirty)) => {
                self.look.fill(false);
                for r in dirty {
                    let x1 = (r.x as usize).saturating_add(r.width as usize).min(w);
                    let y1 = (r.y as usize).saturating_add(r.height as usize).min(h);
                    let (x0, y0) = (r.x as usize, r.y as usize);
                    if x0 >= x1 || y0 >= y1 {
                        continue;
                    }
                    for ty in y0 / TILE..=(y1 - 1) / TILE {
                        for tx in x0 / TILE..=(x1 - 1) / TILE {
                            self.look[ty * cols + tx] = true;
                        }
                    }
                }
            }
            _ => self.look.fill(true),
        }
        // Row by row through memory, as the frame lies.
        for y in 0..h {
            let ty = y / TILE;
            let line = &f.data[y * f.stride..y * f.stride + w * 4];
            for c in 0..cols {
                if self.look[ty * cols + c] {
                    let x0 = c * TILE;
                    let x1 = (x0 + TILE).min(w);
                    self.rows_cur[c * h + y] = self.key.row(&line[x0 * 4..x1 * 4]);
                }
            }
        }
        for ty in 0..self.rows {
            let (y0, y1) = (ty * TILE, (ty * TILE + TILE).min(h));
            for c in 0..cols {
                let i = ty * cols + c;
                let span = c * h + y0..c * h + y1;
                if self.look[i] {
                    self.tiles_cur[i] =
                        self.key
                            .tile(&self.rows_cur[span], TILE.min(w - c * TILE), y1 - y0);
                } else {
                    let (cur, prev) = (&mut self.rows_cur, &self.rows_prev);
                    cur[span.clone()].copy_from_slice(&prev[span]);
                    self.tiles_cur[i] = self.shown[i];
                }
            }
        }
    }

    /// Chooses what each tile becomes. Returns whether any tile is a copy.
    fn decide(&mut self, f: &Frame, key: bool) -> bool {
        if key {
            self.cache.clear();
        }
        let scroll = self.cfg.scroll && !key;
        if scroll {
            for c in 0..self.cols {
                let any = (0..self.rows).any(|ty| {
                    let i = ty * self.cols + c;
                    self.tiles_cur[i] != self.shown[i]
                });
                self.col_dy[c] = if any {
                    self.scroll_candidates(c)
                } else {
                    [0; 2]
                };
            }
        }
        let mut has_copy = false;
        for i in 0..self.tiles_cur.len() {
            let t = self.tiles_cur[i];
            if !key && t == self.shown[i] {
                self.actions[i] = Action::Skip;
                continue;
            }
            let (c, ty) = (i % self.cols, i / self.cols);
            if is_solid(
                f,
                c * TILE,
                ty * TILE,
                TILE.min(self.width - c * TILE),
                TILE.min(self.height - ty * TILE),
            ) {
                self.actions[i] = Action::Literal { solid: true };
                continue;
            }
            if scroll {
                if let Some(dy) = self.copy_from(c, ty) {
                    self.actions[i] = Action::Copy { dy };
                    has_copy = true;
                    continue;
                }
            }
            if let Some(slot) = self.cache.find(t) {
                self.actions[i] = Action::Cached { slot };
                continue;
            }
            if self.cache.len() > 0 {
                self.cache.insert(t);
            }
            self.actions[i] = Action::Literal { solid: false };
        }
        has_copy
    }

    /// The likeliest distances column `c` scrolled by, found by looking up a
    /// few of its changed, non-blank rows among the rows it had before.
    #[allow(clippy::needless_range_loop)]
    fn scroll_candidates(&self, c: usize) -> [i32; 2] {
        let h = self.height;
        let cur = &self.rows_cur[c * h..(c + 1) * h];
        let prev = &self.rows_prev[c * h..(c + 1) * h];
        let telling = |y: usize| {
            cur[y] != prev[y]
                && (y == 0 || cur[y] != cur[y - 1])
                && (y + 1 == h || cur[y] != cur[y + 1])
        };
        let n = (0..h).filter(|&y| telling(y)).count();
        if n == 0 {
            return [0; 2];
        }
        let mut votes = [(0i32, 0u32); 8];
        let mut vote = |dy: i32, by: u32| {
            if let Some(v) = votes.iter_mut().find(|v| v.0 == dy && v.1 > 0) {
                v.1 += by;
            } else if let Some(v) = votes.iter_mut().min_by_key(|v| v.1) {
                if v.1 == 0 {
                    *v = (dy, by);
                }
            }
        };
        if self.sess.last_dy != 0 {
            vote(self.sess.last_dy, 1);
        }
        let samples = n.min(6);
        let mut k = 0;
        let mut seen = 0;
        for y in 0..h {
            if !telling(y) {
                continue;
            }
            if seen == (k * n) / samples {
                k += 1;
                // The nearest few rows of the last frame that match it.
                let mut found = 0;
                for d in 1..h {
                    for s in [y as isize - d as isize, (y + d) as isize] {
                        if s >= 0 && (s as usize) < h && prev[s as usize] == cur[y] {
                            vote(s as i32 - y as i32, 2);
                            found += 1;
                        }
                    }
                    if found >= 3 || (d > y && y + d >= h) {
                        break;
                    }
                }
                if k == samples {
                    break;
                }
            }
            seen += 1;
        }
        votes.sort_unstable_by_key(|v| std::cmp::Reverse(v.1));
        [votes[0].0, votes[1].0]
    }

    /// Whether tile (c, ty) is exactly what the viewer showed `dy` rows below.
    fn copy_from(&self, c: usize, ty: usize) -> Option<i32> {
        let h = self.height;
        let (y0, y1) = (ty * TILE, (ty * TILE + TILE).min(h));
        let cur = &self.rows_cur[c * h + y0..c * h + y1];
        let prev = &self.rows_prev[c * h..(c + 1) * h];
        self.col_dy[c].into_iter().find(|&dy| {
            if dy == 0 {
                return false;
            }
            let s0 = y0 as i64 + dy as i64;
            if s0 < 0 || s0 + (y1 - y0) as i64 > h as i64 {
                return false;
            }
            prev[s0 as usize..s0 as usize + (y1 - y0)] == *cur
        })
    }

    fn code(
        &mut self,
        f: &Frame,
        key: bool,
        has_copy: bool,
        out: &mut Vec<u8>,
        st: &mut EncodeStats,
    ) {
        if key {
            *self.model = Model::new();
            self.sess = Session::default();
            self.pred.clear();
        }
        let n = self.cache.len() as u32;
        // Where the viewer's next insertion goes, as it decodes this packet.
        let mut ins = if n == 0 {
            0
        } else {
            let literal = self
                .actions
                .iter()
                .filter(|a| matches!(a, Action::Literal { solid: false }))
                .count() as u32;
            (self.cache.next + n - literal % n) % n
        };
        let mut rc = RcEnc::new(out);
        let m = &mut *self.model;
        for i in 0..self.actions.len() {
            let (c, ty) = (i % self.cols, i / self.cols);
            let a = self.actions[i];
            let ch = a != Action::Skip;
            self.changed[i] = ch;
            if !key {
                let ctx = (c > 0 && self.changed[i - 1]) as usize
                    | ((ty > 0 && self.changed[i - self.cols]) as usize) << 1;
                rc.bit(&mut m.changed[ctx], ch as u32);
            }
            if !ch {
                st.unchanged += 1;
                continue;
            }
            if has_copy {
                rc.bit(&mut m.is_copy[0], matches!(a, Action::Copy { .. }) as u32);
            }
            if n > 0 && !matches!(a, Action::Copy { .. }) {
                rc.bit(
                    &mut m.is_cached[0],
                    matches!(a, Action::Cached { .. }) as u32,
                );
            }
            match a {
                Action::Skip => {}
                Action::Copy { dy } => {
                    st.copied += 1;
                    if rc.bit(&mut m.dy_same[0], (dy == self.sess.last_dy) as u32) == 0 {
                        let z = ((dy << 1) ^ (dy >> 31)) as u32;
                        rc.direct(z, 16);
                    }
                    self.sess.last_dy = dy;
                }
                Action::Cached { slot } => {
                    st.cached += 1;
                    if rc.bit(
                        &mut m.slot_next[0],
                        (slot == (self.sess.last_slot + 1) % n) as u32,
                    ) == 0
                    {
                        let r = (ins + n - 1 - slot) % n;
                        let k = 32 - r.leading_zeros();
                        tree(&mut rc, &mut m.slot_class, 4, k);
                        if k >= 2 {
                            rc.direct(r - (1 << (k - 1)), k - 1);
                        }
                    }
                    self.sess.last_slot = slot;
                }
                Action::Literal { solid } => {
                    st.literal += 1;
                    let (x0, y0) = (c * TILE, ty * TILE);
                    let (w, h) = (TILE.min(self.width - x0), TILE.min(self.height - y0));
                    load(f, x0, y0, w, h, &mut self.px[..]);
                    if solid {
                        st.solid += 1;
                        let _ = tile::code_tile(
                            &mut rc,
                            m,
                            &mut self.pred,
                            &mut self.sess,
                            &mut self.px[..],
                            w,
                            h,
                            MODE_SOLID,
                        );
                        continue;
                    }
                    let mode = MODE_PIXELS;
                    let mark = rc.mark();
                    let before = rc.len();
                    Model::clone_from(&mut self.snap, m);
                    let sess = self.sess;
                    self.pred.begin();
                    let _ = tile::code_tile(
                        &mut rc,
                        m,
                        &mut self.pred,
                        &mut self.sess,
                        &mut self.px[..],
                        w,
                        h,
                        mode,
                    );
                    if rc.len() - before > w * h * 3 + 8 {
                        rc.reset_to(mark);
                        m.clone_from(&self.snap);
                        self.sess = sess;
                        self.pred.undo();
                        let _ = tile::code_tile(
                            &mut rc,
                            m,
                            &mut self.pred,
                            &mut self.sess,
                            &mut self.px[..],
                            w,
                            h,
                            MODE_RAW,
                        );
                    }
                    if n > 0 {
                        ins = (ins + 1) % n;
                    }
                }
            }
        }
        rc.finish();
    }
}

#[inline]
fn px_at(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], 0])
}

fn is_solid(f: &Frame, x0: usize, y0: usize, w: usize, h: usize) -> bool {
    let first = px_at(f.data, y0 * f.stride + x0 * 4);
    (y0..y0 + h).all(|y| {
        let o = y * f.stride + x0 * 4;
        f.data[o..o + w * 4]
            .chunks_exact(4)
            .all(|p| u32::from_le_bytes([p[0], p[1], p[2], 0]) == first)
    })
}

/// Copies a tile out of the frame as `0x00RRGGBB` pixels.
fn load(f: &Frame, x0: usize, y0: usize, w: usize, h: usize, px: &mut [u32]) {
    for y in 0..h {
        let o = (y0 + y) * f.stride + x0 * 4;
        let row = &f.data[o..o + w * 4];
        let dst = &mut px[y * w..(y + 1) * w];
        match f.format {
            PixelFormat::Bgrx => {
                for (d, p) in dst.iter_mut().zip(row.chunks_exact(4)) {
                    *d = (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32;
                }
            }
            PixelFormat::Rgbx => {
                for (d, p) in dst.iter_mut().zip(row.chunks_exact(4)) {
                    *d = (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32;
                }
            }
        }
    }
}
