use crate::cache::CacheIndex;
use crate::fast::{self, Fast, RowIndex, Work};
use crate::hash::{H128, Key};
use crate::rc::{Coder, RcEnc, tree};
use crate::tile::{
    self, MODE_PICTURE, MODE_PIXELS, MODE_RAW, MODE_SOLID, Model, Pred, Session, TILE, TILE_PX,
};
use crate::{
    Error, FLAG_COPY, FLAG_KEY, FLAG_SIDE, FLAG_UP, Frame, MAX_CACHE_TILES, PixelFormat, VERSION,
    check_size,
};

/// How an [`Encoder`] works.
#[derive(Clone, Copy, Debug)]
pub struct EncoderConfig {
    /// How many tiles the viewer keeps to be reused: 0, or a power of two
    /// up to [`MAX_CACHE_TILES`]. Each costs the viewer 16 KB and the
    /// encoder 17 bytes. The default, 2048, is 32 MB on the viewer's side: enough for three or four full HD windows to come back from it.
    pub cache_tiles: u32,
    /// Whether to look for content that scrolled.
    pub scroll: bool,
    /// 0 keeps everything lossless (the default). From 1 to 100, tiles that
    /// look like a photo or video (too much detail to be text, icons or
    /// lines) are sent lossy at about this JPEG quality, which is far
    /// smaller. Text and the rest of the screen stay exact.
    pub picture_quality: u8,
    /// With `picture_quality` on: how many frames a lossy tile must stay
    /// unchanged before it is sent again exactly. 0 never sends it again.
    pub sharpen_after: u32,
    /// Trades size for CPU: off by default. When on, the encoder guesses each
    /// changed pixel from its neighbours with one table lookup and sends only
    /// the wrong guesses, and keeps no copy of the viewer's screen. Still
    /// exact; encoding and decoding take a fraction of the time.
    pub fast: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        EncoderConfig {
            cache_tiles: 2048,
            scroll: true,
            picture_quality: 0,
            sharpen_after: 0,
            fast: false,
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
    /// Tiles sent lossy, as pictures (only with `picture_quality`).
    pub picture: u32,
    /// Tiles the viewer took from its cache.
    pub cached: u32,
    /// Tiles copied from where they were before a scroll.
    pub copied: u32,
    /// Literal tiles predicted from somewhere else on the screen.
    pub moved: u32,
    /// Tiles left as they were.
    pub unchanged: u32,
    pub bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Skip,
    Literal { solid: bool, picture: bool },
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
    /// A bit for each column of tiles with something copied from higher up.
    up: Vec<u8>,
    cache: CacheIndex,
    model: Box<Model>,
    snap: Box<Model>,
    sess: Session,
    pred: Pred,
    fast: Fast,
    work: Work,
    row_index: RowIndex,
    px: Box<[u32; TILE_PX]>,
    old: Box<[u32; TILE_PX]>,
    /// The viewer's pixels at a literal tile's motion vector.
    moved: Box<[u32; TILE_PX]>,
    /// Whether the viewer shows each tile lossy, and for how many frames it
    /// has not changed since.
    lossy: Vec<bool>,
    calm: Vec<u32>,
    /// The viewer's screen, `0x00RRGGBB`, row by row.
    screen: Vec<u32>,
    /// The packet's side stream, until it goes after the coded tiles.
    side: Vec<u8>,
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
                "pressa-screen: cache_tiles must be 0 or a power of two up to {MAX_CACHE_TILES}"
            ),
        }
    }

    pub fn try_new(cfg: EncoderConfig) -> Result<Encoder, Error> {
        let n = cfg.cache_tiles;
        if n > MAX_CACHE_TILES || (n != 0 && !n.is_power_of_two()) || cfg.picture_quality > 100 {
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
            up: Vec::new(),
            cache: CacheIndex::new(n as usize),
            model: Box::new(Model::new()),
            snap: Box::new(Model::new()),
            sess: Session::default(),
            pred: Pred::new(),
            fast: Fast::new(),
            work: Work::new(),
            row_index: RowIndex::new(if cfg.fast { n as usize } else { 0 }),
            px: Box::new([0; TILE_PX]),
            old: Box::new([0; TILE_PX]),
            moved: Box::new([0; TILE_PX]),
            lossy: Vec::new(),
            calm: Vec::new(),
            screen: Vec::new(),
            side: Vec::new(),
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
        self.up.clear();
        self.up.resize(self.cols.div_ceil(8), 0);
        self.screen.clear();
        if self.cfg.fast {
            // Every tile at its largest, and one that is then sent raw.
            // Every tile at its largest.
            self.side.clear();
            self.side
                .resize(crate::max_packet_len(w as u32, h as u32), 0);
        } else {
            self.screen.resize(w * h, 0);
        }
        self.lossy.clear();
        self.lossy.resize(tiles, false);
        self.calm.clear();
        self.calm.resize(tiles, 0);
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
        if key {
            self.col_dy.fill([0; 2]);
        }
        let has_copy = self.decide(f, key);

        out.clear();
        out.push(
            if key { FLAG_KEY } else { 0 }
                | if has_copy { FLAG_COPY } else { 0 }
                | if self.cfg.fast { FLAG_SIDE } else { 0 },
        );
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
        if self.code(f, key, has_copy, out, &mut stats) {
            out[0] |= FLAG_UP;
            out.extend_from_slice(&self.up);
        }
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
        // Eight rows at a time: the processor then fetches eight lines of
        // the frame ahead at once, which takes half the time one after the
        // other does. Reading the frame is most of the cost.
        const TOGETHER: usize = 8;
        for y0 in (0..h).step_by(TOGETHER) {
            let ty = y0 / TILE;
            for c in 0..cols {
                if !self.look[ty * cols + c] {
                    continue;
                }
                let (x0, x1) = (c * TILE * 4, (c * TILE + TILE).min(w) * 4);
                for y in y0..(y0 + TOGETHER).min(h) {
                    let line = &f.data[y * f.stride..];
                    self.rows_cur[c * h + y] = self.key.row(&line[x0..x1]);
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
            self.lossy.fill(false);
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
            let (c, ty) = (i % self.cols, i / self.cols);
            if !key && t == self.shown[i] {
                self.actions[i] = Action::Skip;
                // A lossy tile that has settled is sent again, exactly.
                if self.lossy[i] && self.cfg.sharpen_after > 0 {
                    self.calm[i] += 1;
                    if self.calm[i] >= self.cfg.sharpen_after {
                        self.actions[i] = Action::Literal {
                            solid: false,
                            picture: false,
                        };
                        if self.cache.len() > 0 {
                            self.cache.insert(t);
                        }
                    }
                }
                continue;
            }
            self.calm[i] = 0;
            // One colour: a first row of one colour, and every row like it.
            let (y0, y1) = (ty * TILE, (ty * TILE + TILE).min(self.height));
            let rows = &self.rows_cur[c * self.height + y0..c * self.height + y1];
            if rows.iter().all(|r| *r == rows[0])
                && is_solid(f, c * TILE, y0, TILE.min(self.width - c * TILE), 1)
            {
                self.actions[i] = Action::Literal {
                    solid: true,
                    picture: false,
                };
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
            let (x0, y0) = (c * TILE, ty * TILE);
            if self.cfg.picture_quality > 0
                && is_picture(
                    f,
                    x0,
                    y0,
                    TILE.min(self.width - x0),
                    TILE.min(self.height - y0),
                )
            {
                self.actions[i] = Action::Literal {
                    solid: false,
                    picture: true,
                };
                continue;
            }
            if self.cache.len() > 0 {
                self.cache.insert(t);
            }
            self.actions[i] = Action::Literal {
                solid: false,
                picture: false,
            };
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
        let mut misses = 0;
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
                misses = if found == 0 { misses + 1 } else { 0 };
                // Nothing like a scroll here: a new window, a redrawn page.
                if k == samples || misses == 2 {
                    break;
                }
            }
            seen += 1;
        }
        votes.sort_unstable_by_key(|v| std::cmp::Reverse(v.1));
        let [(a, for_a), (b, for_b), ..] = votes;
        // Copies from higher up cost the viewer twice: it first has to put
        // aside what they may need. When as much of the column could go the
        // other way, as where lines repeat, the fast mode takes that, and
        // finds the other rows in the cache instead.
        match (self.cfg.fast, a.signum(), b.signum()) {
            (true, 1, -1) => [a, 0],
            (true, -1, 1) if for_b * 2 >= for_a => [b, 0],
            _ => [a, b],
        }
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
            let s1 = s0 as usize + (y1 - y0);
            // The viewer's pixels there must be exact, or the copy is not.
            let clean =
                (s0 as usize / TILE..=(s1 - 1) / TILE).all(|t| !self.lossy[t * self.cols + c]);
            clean && prev[s0 as usize..s1] == *cur
        })
    }

    /// Codes the tiles. Returns whether anything is copied from higher up.
    fn code(
        &mut self,
        f: &Frame,
        key: bool,
        has_copy: bool,
        out: &mut Vec<u8>,
        st: &mut EncodeStats,
    ) -> bool {
        if key {
            *self.model = Model::new();
            self.sess = Session::default();
            self.pred.clear();
            self.fast.clear();
            self.row_index.clear();
        }
        self.up.fill(0);
        let n = self.cache.len() as u32;
        // Where the viewer's next insertion goes, as it decodes this packet.
        let mut ins = if n == 0 {
            0
        } else {
            let literal = self
                .actions
                .iter()
                .filter(|a| {
                    matches!(
                        a,
                        Action::Literal {
                            solid: false,
                            picture: false
                        }
                    )
                })
                .count() as u32;
            (self.cache.next + n - literal % n) % n
        };
        // Tiles in a row that found no motion: after a few, stop searching.
        let mut mv_miss = 0u32;
        let fast = self.cfg.fast;
        self.sess.fast = fast;
        let mut rc = RcEnc::new(out, &mut self.side);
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
                    self.up[c / 8] |= ((dy < 0) as u8) << (c % 8);
                    let (x0, y0) = (c * TILE, ty * TILE);
                    let (w, h) = (TILE.min(self.width - x0), TILE.min(self.height - y0));
                    if !fast {
                        for r in 0..h {
                            let o = (y0 + r) * self.width + x0;
                            load(f, x0, y0 + r, w, 1, &mut self.screen[o..o + w]);
                        }
                    }
                    self.lossy[i] = false;
                    if rc.bit(&mut m.dy_same[0], (dy == self.sess.last_dy) as u32) == 0 {
                        let z = ((dy << 1) ^ (dy >> 31)) as u32;
                        rc.direct(z, 16);
                    }
                    self.sess.last_dy = dy;
                }
                Action::Cached { slot } => {
                    st.cached += 1;
                    let (x0, y0) = (c * TILE, ty * TILE);
                    let (w, h) = (TILE.min(self.width - x0), TILE.min(self.height - y0));
                    if !fast {
                        for r in 0..h {
                            let o = (y0 + r) * self.width + x0;
                            load(f, x0, y0 + r, w, 1, &mut self.screen[o..o + w]);
                        }
                    }
                    self.lossy[i] = false;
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
                    self.sess.row_base = (slot + 1) * TILE as u32;
                }
                Action::Literal { solid, picture } => {
                    st.literal += 1;
                    let (x0, y0) = (c * TILE, ty * TILE);
                    let (w, h) = (TILE.min(self.width - x0), TILE.min(self.height - y0));
                    if solid {
                        // `code_tile` fills in the rest.
                        load(f, x0, y0, 1, 1, &mut self.px[..]);
                    } else if !fast || picture {
                        load(f, x0, y0, w, h, &mut self.px[..]);
                    }
                    let mv = if key {
                        None
                    } else {
                        let mv = if solid || picture {
                            None
                        } else if fast {
                            fast_hints(
                                &mut self.work.kind,
                                &self.rows_cur,
                                &self.rows_prev,
                                &self.lossy,
                                self.col_dy[c],
                                self.cols,
                                self.height,
                                i,
                                y0,
                                h,
                            )
                        } else {
                            find_mv(
                                &self.screen,
                                self.width,
                                self.height,
                                &self.px[..],
                                self.sess.last_mv,
                                x0,
                                y0,
                                w,
                                h,
                                mv_miss < 8,
                            )
                        };
                        if !(solid || picture) {
                            mv_miss = if mv.is_some() { 0 } else { mv_miss + 1 };
                        }
                        let mv = tile::code_mv(&mut rc, m, &mut self.sess, mv).unwrap_or(None);
                        st.moved += mv.is_some() as u32;
                        let up = fast && mv.is_some_and(|v| v.1 < 0);
                        self.up[c / 8] |= (up as u8) << (c % 8);
                        if let (Some(v), false) = (mv, fast) {
                            let (sw, sh, scr) = (self.width, self.height, &self.screen);
                            tile::fetch(
                                |x, y, out: &mut [u32]| {
                                    let o = y * sw + x;
                                    out.copy_from_slice(&scr[o..o + out.len()]);
                                },
                                sw,
                                sh,
                                x0,
                                y0,
                                w,
                                h,
                                v,
                                &mut self.moved[..],
                            );
                        }
                        mv
                    };
                    if solid {
                        st.solid += 1;
                        let v = self.px[0];
                        let _ = tile::code_mode(&mut rc, m, &self.sess, MODE_SOLID);
                        tile::code_solid(&mut rc, m, &mut self.sess, v);
                        self.lossy[i] = false;
                        if !fast {
                            self.px[..w * h].fill(v);
                            show(&mut self.screen, self.width, &self.px[..], x0, y0, w, h);
                        }
                        continue;
                    }
                    let mode = if picture { MODE_PICTURE } else { MODE_PIXELS };
                    self.sess.quality = self.cfg.picture_quality;
                    self.sess.plain = false;
                    if fast && !picture {
                        self.sess.edges = self.cfg.picture_quality == 0;
                        if key {
                            self.work.kind.fill(0);
                        }
                        let col = c * self.height + y0;
                        let above = (self.sess.edges && y0 > 0).then(|| self.rows_cur[col - 1]);
                        let rows = &self.rows_cur[col..col + h];
                        let base = self.sess.row_base;
                        let index = &self.row_index;
                        let coded = index.mark(&mut self.work, rows, above, w, base, ins);
                        let photo = load_fast(f, &mut self.work, coded, x0, y0, w, h);
                        let _ = tile::code_mode(&mut rc, m, &self.sess, mode);
                        // The fast coder never needs to go back: it sends
                        // pixels as they are itself when that is smaller.
                        if photo {
                            load(f, x0, y0, w, h, &mut self.px[..]);
                            let px = &self.px[..w * h];
                            fast::code_photo(&mut rc, m, &mut self.fast, px, w, h);
                        } else {
                            fast::code(
                                &mut rc,
                                m,
                                &mut self.sess,
                                &mut self.fast,
                                &mut self.work,
                                n * TILE as u32,
                                w,
                                h,
                            );
                        }
                        if n > 0 {
                            self.row_index.insert(ins, rows, w);
                            ins = (ins + 1) % n;
                            self.sess.row_base = self.sess.row_base.wrapping_add(TILE as u32);
                        }
                        self.lossy[i] = false;
                        continue;
                    } else if !picture {
                        let px = &self.px[..w * h];
                        self.sess.plain = pictureish(|x, y| px[y * w + x], w, h, 2);
                    }
                    // Only the tiles of the other mode are guessed from it.
                    let prev = if key || fast {
                        None
                    } else {
                        for r in 0..h {
                            let o = (y0 + r) * self.width + x0;
                            self.old[r * w..(r + 1) * w].copy_from_slice(&self.screen[o..o + w]);
                        }
                        Some(&self.old[..w * h])
                    };
                    let mark = rc.mark();
                    let before = rc.len();
                    // The packet buffer never holds more than a raw tile.
                    rc.limit(w * h * 3 + 16);
                    Model::clone_from(&mut self.snap, m);
                    let sess = self.sess;
                    self.pred.begin();
                    let mode = tile::code_mode(&mut rc, m, &self.sess, mode).unwrap_or(mode);
                    let _ = tile::code_tile(
                        &mut rc,
                        m,
                        &mut self.pred,
                        &self.sess,
                        &mut self.px[..],
                        prev,
                        mv.map(|_| &self.moved[..w * h]),
                        w,
                        h,
                        mode,
                    );
                    let mut lossy = picture;
                    if rc.len() - before > w * h * 3 + 8 || rc.overflowed() {
                        rc.reset_to(mark);
                        m.clone_from(&self.snap);
                        self.sess = sess;
                        self.pred.undo();
                        // Exact pixels after all; cached only if the first
                        // pass counted on it.
                        load(f, x0, y0, w, h, &mut self.px[..]);
                        self.sess.raw_keep = !picture;
                        lossy = false;
                        let _ = tile::code_mode(&mut rc, m, &self.sess, MODE_RAW);
                        let _ = tile::code_tile(
                            &mut rc,
                            m,
                            &mut self.pred,
                            &self.sess,
                            &mut self.px[..],
                            None,
                            None,
                            w,
                            h,
                            MODE_RAW,
                        );
                    } else {
                        rc.unlimit();
                    }
                    if lossy {
                        st.picture += 1;
                    }
                    if !picture && n > 0 {
                        ins = (ins + 1) % n;
                        self.sess.row_base = self.sess.row_base.wrapping_add(TILE as u32);
                    }
                    self.lossy[i] = lossy;
                    if !fast {
                        show(&mut self.screen, self.width, &self.px[..], x0, y0, w, h);
                    }
                }
            }
        }
        let used = rc.finish();
        if fast {
            out.extend_from_slice(&self.side[..used]);
            out.extend_from_slice(&(used as u32).to_le_bytes());
        }
        self.up.iter().any(|b| *b != 0)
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

/// Whether a tile looks like a photo or video rather than text, icons and
/// lines: at least half its pixels differ from both their left and upper
/// neighbours, and it has hundreds of colours.
fn is_picture(f: &Frame, x0: usize, y0: usize, w: usize, h: usize) -> bool {
    pictureish(
        |x, y| {
            let o = (y0 + y) * f.stride + (x0 + x) * 4;
            u32::from_le_bytes([f.data[o], f.data[o + 1], f.data[o + 2], 0])
        },
        w,
        h,
        2,
    )
}

fn pictureish(at: impl Fn(usize, usize) -> u32, w: usize, h: usize, step: usize) -> bool {
    if w < 8 || h < 8 {
        return false;
    }
    let mut new = 0;
    let mut total = 0;
    let mut seen = [0u64; 64];
    for y in (1..h).step_by(step) {
        for x in 1..w {
            let p = at(x, y);
            total += 1;
            if p != at(x - 1, y) && p != at(x, y - 1) {
                new += 1;
            }
            let b = (p.wrapping_mul(0x9E37_79B1) >> 20) as usize;
            seen[b >> 6] |= 1 << (b & 63);
        }
    }
    let colours: u32 = seen.iter().map(|v| v.count_ones()).sum();
    new * 2 > total && colours * step as u32 > 512
}

/// Copies a tile out of the frame as `0x00RRGGBB` pixels.
fn load(f: &Frame, x0: usize, y0: usize, w: usize, h: usize, px: &mut [u32]) {
    for y in 0..h {
        let o = (y0 + y) * f.stride + x0 * 4;
        let row = &f.data[o..o + w * 4];
        let dst = &mut px[y * w..(y + 1) * w];
        // Little-endian B, G, R, X is 0xXXRRGGBB already.
        match f.format {
            PixelFormat::Bgrx => {
                for (d, p) in dst.iter_mut().zip(row.chunks_exact(4)) {
                    *d = u32::from_le_bytes([p[0], p[1], p[2], p[3]]) & 0xFF_FFFF;
                }
            }
            PixelFormat::Rgbx => {
                for (d, p) in dst.iter_mut().zip(row.chunks_exact(4)) {
                    *d = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) >> 8;
                }
            }
        }
    }
}

/// Looks for where on the viewer's screen the tile in `px` came from: a
/// chart sliding sideways, a window dragged. Only the pixels that changed
/// count, so a plain background matching everywhere decides nothing.
#[allow(clippy::too_many_arguments)]
fn find_mv(
    screen: &[u32],
    width: usize,
    height: usize,
    px: &[u32],
    last_mv: (i32, i32),
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    search: bool,
) -> Option<(i32, i32)> {
    const RANGE: i32 = 128;
    const PROBES: usize = 32;
    let (sw, sh) = (width as i64, height as i64);
    let at = |x: i64, y: i64| -> Option<u32> {
        (x >= 0 && y >= 0 && x < sw && y < sh).then(|| screen[(y * sw + x) as usize])
    };
    // Changed pixels on a grid, and the edges among them for the search.
    const SAMPLES: usize = 1024;
    let mut probes = [(0u8, 0u8); PROBES];
    let mut samples = [(0u8, 0u8); SAMPLES];
    let (mut np, mut changed) = (0, 0usize);
    for r in (0..h).step_by(2) {
        let line = &screen[(y0 + r) * width + x0..][..w];
        for col in (0..w).step_by(2) {
            let p = px[r * w + col];
            if p == line[col] {
                continue;
            }
            if changed < SAMPLES {
                samples[changed] = (r as u8, col as u8);
            }
            changed += 1;
            if col > 0 && p != px[r * w + col - 1] && np < PROBES && changed % 3 == 1 {
                probes[np] = (r as u8, col as u8);
                np += 1;
            }
        }
    }
    // At most a few hundred of them, spread over the tile.
    let step = changed.div_ceil(256).max(1);
    let samples = &samples[..changed.min(SAMPLES)];
    let changed = samples.iter().step_by(step).count() as u32;
    // How many of the changed pixels a vector explains.
    let score = |mv: (i32, i32)| -> u32 {
        samples
            .iter()
            .step_by(step)
            .filter(|&&(r, col)| {
                let (r, col) = (r as usize, col as usize);
                let (x, y) = (
                    (x0 + col) as i64 + mv.0 as i64,
                    (y0 + r) as i64 + mv.1 as i64,
                );
                at(x, y) == Some(px[r * w + col])
            })
            .count() as u32
    };
    if changed < 4 || np == 0 {
        return None;
    }
    let mut best = (changed / 3, None);
    let consider = |best: &mut (u32, Option<(i32, i32)>), mv: (i32, i32)| {
        if mv != (0, 0) {
            let s = score(mv);
            if s > best.0 {
                *best = (s, Some(mv));
            }
        }
    };
    // Tiles of one moving thing share its vector.
    consider(&mut best, last_mv);
    if best.0 * 8 >= changed * 7 || !search {
        return best.1;
    }
    // Votes for each shift along each axis: every place a probe's colour
    // is found on its row and on its column of the viewer's screen.
    const SPAN: usize = 2 * RANGE as usize + 1;
    let mut votes = [[0u8; SPAN]; 2];
    for &(r, col) in &probes[..np] {
        let (r, col) = (r as usize, col as usize);
        let p = px[r * w + col];
        let (x, y) = (x0 + col, y0 + r);
        let lo = x.saturating_sub(RANGE as usize);
        let hi = (x + RANGE as usize + 1).min(width);
        let line = &screen[y * width + lo..y * width + hi];
        let off = RANGE as usize - (x - lo);
        for (v, &q) in votes[0][off..off + line.len()].iter_mut().zip(line) {
            *v += (q == p) as u8;
        }
        let lo = y.saturating_sub(RANGE as usize);
        let hi = (y + RANGE as usize + 1).min(height);
        let off = RANGE as usize - (y - lo);
        for (v, yy) in votes[1][off..off + hi - lo].iter_mut().zip(lo..hi) {
            *v += (screen[yy * width + x] == p) as u8;
        }
    }
    for (axis, votes) in votes.iter_mut().enumerate() {
        votes[RANGE as usize] = 0; // no shift at all is not a vector
        for _ in 0..2 {
            let (d, &n) = votes
                .iter()
                .enumerate()
                .max_by_key(|v| *v.1)
                .unwrap_or((0, &0));
            if n as usize * 4 < np {
                break;
            }
            votes[d] = 0;
            let d = d as i32 - RANGE;
            consider(&mut best, if axis == 0 { (d, 0) } else { (0, d) });
        }
    }
    best.1
}

/// Writes a tile into the viewer's screen as the encoder tracks it.
fn show(screen: &mut [u32], width: usize, px: &[u32], x0: usize, y0: usize, w: usize, h: usize) {
    for r in 0..h {
        let o = (y0 + r) * width + x0;
        screen[o..o + w].copy_from_slice(&px[r * w..(r + 1) * w]);
    }
}

/// Loads what the fast coder needs of a tile with `coded` rows to code:
/// them, what is around the tile, and the rows they are guessed from.
/// Returns whether the tile is a photo, which is better coded as one.
fn load_fast(
    f: &Frame,
    t: &mut Work,
    coded: usize,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> bool {
    if coded == 0 {
        return false;
    }
    let (kind, pad) = (&t.kind, &mut t.pad);
    fast::fill_edges(pad, f.width as usize, x0, y0, w, h, |x, y, out| {
        load(f, x, y, out.len(), 1, out)
    });
    for r in 0..h {
        if kind[r..h.min(r + 3)].contains(&fast::CODED) {
            let o = fast::F_ORIGIN + r * fast::F_STRIDE;
            load(f, x0, y0 + r, w, 1, &mut pad[o..o + w]);
        }
    }
    let at = |x: usize, y: usize| pad[fast::F_ORIGIN + y * fast::F_STRIDE + x];
    coded * 4 > h * 3 && fast::busy(pad, w, h) && pictureish(at, w, h, 8)
}

/// For the fast coder: marks the rows of tile `i` the viewer already
/// shows, there or at one vertical shift, which it returns as a motion
/// vector when a few rows are found at it.
#[allow(clippy::too_many_arguments, clippy::needless_range_loop)]
fn fast_hints(
    hint: &mut [u8; TILE],
    rows_cur: &[H128],
    rows_prev: &[H128],
    lossy: &[bool],
    dys: [i32; 2],
    cols: usize,
    height: usize,
    i: usize,
    y0: usize,
    h: usize,
) -> Option<(i32, i32)> {
    let c = i % cols;
    hint.fill(0);
    if lossy[i] {
        return None;
    }
    let cur = &rows_cur[c * height..(c + 1) * height];
    let prev = &rows_prev[c * height..(c + 1) * height];
    for r in 0..h {
        hint[r] = (cur[y0 + r] == prev[y0 + r]) as u8;
    }
    let found = |r: usize, dy: i32| {
        let s = (y0 + r) as i64 + dy as i64;
        s >= 0
            && s < height as i64
            && prev[s as usize] == cur[y0 + r]
            && !lossy[s as usize / TILE * cols + c]
    };
    let mut best = (0, 0);
    for dy in dys {
        if dy == 0 || dy.abs() > tile::MAX_MV {
            continue;
        }
        let n = (0..h).filter(|&r| hint[r] == 0 && found(r, dy)).count();
        if n > best.0 {
            best = (n, dy);
        }
    }
    if best.0 < 2 {
        return None;
    }
    for r in 0..h {
        if hint[r] == 0 && found(r, best.1) {
            hint[r] = 2;
        }
    }
    Some((0, best.1))
}
