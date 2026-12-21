//! A context-mixing coder for Burrows-Wheeler output.
//!
//! Sorted text is mostly runs, so each byte is coded as a short chain of
//! yes/no questions, cheapest first: is it the previous byte again? If not,
//! is it the byte that came before the current run? Only if both fail is
//! the byte spelled out, as two 16-way choices. Most bytes cost one
//! decision.
//!
//! For each yes/no question five small counters, each looking at a
//! different context, give the probability of a yes. A mixer combines them
//! with weights it learns as it goes and a secondary estimator refines the
//! result. A spelled-out byte uses adaptive frequency tables, four per
//! half byte, averaged. A range coder turns the probabilities into bytes.
//! The decoder runs the same models, so it follows every step.

use crate::bwt;

// --- probability helpers -------------------------------------------------

/// Logistic function scaled to 12 bits: maps -2047..=2047 to 0..=4095.
const fn squash(d: i32) -> i32 {
    const T: [i32; 33] = [
        1, 2, 3, 6, 10, 16, 27, 45, 73, 120, 194, 310, 488, 747, 1101, 1546, 2047, 2549, 2994,
        3348, 3607, 3785, 3901, 3975, 4024, 4050, 4068, 4079, 4085, 4089, 4092, 4093, 4094,
    ];
    if d > 2047 {
        return 4095;
    }
    if d < -2047 {
        return 0;
    }
    let w = d & 127;
    let i = ((d >> 7) + 16) as usize;
    (T[i] * (128 - w) + T[i + 1] * w + 64) >> 7
}

/// Inverse of `squash`: ln(p / (1 - p)) for a 12-bit `p`.
static STRETCH: [i16; 4096] = {
    let mut t = [0i16; 4096];
    let mut pi = 0;
    let mut x = -2047;
    while x <= 2047 {
        let v = squash(x);
        let mut i = pi;
        while i <= v {
            t[i as usize] = x as i16;
            i += 1;
        }
        pi = v + 1;
        x += 1;
    }
    while pi < 4096 {
        t[pi as usize] = 2047;
        pi += 1;
    }
    t
};

#[inline(always)]
fn stretch(p: i32) -> i32 {
    STRETCH[p as usize] as i32
}

// --- model ---------------------------------------------------------------

/// Counters read per decision, and mixer inputs (the counters and a constant).
const N: usize = 5;
const N_IN: usize = N + 1;

// Counter tables, in one array. The first group is small and cleared for
// every block; the rest is cleared a row at a time, on first use.
const A0: usize = 0; // [run][c1], fast
const A0B: usize = A0 + 4096; // [run][c1], slow
const A2: usize = A0B + 4096; // [last 8 answers][run, capped]
const A3: usize = A2 + 1024; // [c1][last 4 answers]
const B1: usize = A3 + 4096; // [pd]
const B2: usize = B1 + 256; // [last 8 answers]
const B3: usize = B2 + 256; // [run, capped][c1]
const EAGER: usize = B3 + 1024;
const A1: usize = EAGER; // [c1][pd]
const B0: usize = A1 + 65536; // [c1][pd], fast
const B0B: usize = B0 + 65536; // [c1][pd], slow
const T_LEN: usize = B0B + 65536;

// Frequency tables for spelled-out bytes. A context owns 17 rows of 16
// cumulative counts: one for the high half byte, then one per high half for
// the low half.
const ROWS: usize = 17 * 16;
const HASH_BITS: u32 = 14;
const F1: usize = 0; // [c1], fast
const F1B: usize = F1 + 256 * ROWS; // [p2]
const F2: usize = F1B + 256 * ROWS; // [pd]
const F3: usize = F2 + 256 * ROWS; // [hash(c1, pd)]
const F_LEN: usize = F3 + (ROWS << HASH_BITS);
/// How fast each frequency table moves.
const RATE_F: [u32; 4] = [4, 5, 5, 4];
/// Weight sets for the frequency tables, and the sum of one set.
const FW_SETS: usize = 512;
const FW_ONE: u32 = 1 << 12;
const FW_MIN: u32 = 64;
const FW_RATE: u32 = 3;
/// Frequencies sum to this.
const F_BITS: u32 = 15;

// Mixer weight sets.
const MIX_A: usize = 0; // [run]
const MIX_B: usize = MIX_A + 16 * N_IN; // [run, capped]
const MIX_LEN: usize = MIX_B + 4 * N_IN;

// Refinement tables: 33 points per context.
const APM_A: usize = 0; // [c1][run]
const APM_B: usize = APM_A + 256 * 16 * 33; // [c1]
const APM_LEN: usize = APM_B + 256 * 33;

/// How fast each counter of a decision moves: a step of 1/2^rate.
const RATE_A: [u32; N] = [4, 6, 4, 5, 5];
const RATE_B: [u32; N] = [4, 6, 5, 5, 5];

/// A counter that has seen nothing: probability one half.
const FRESH: u16 = 1 << 15;

/// The adaptive state both ends keep in step. About 3 MB.
pub(crate) struct Model {
    t: Vec<u16>,
    mix: Vec<i32>,
    apm: Vec<u16>,
    f: Vec<u16>,
    fw: Vec<u32>, // [set][4]: how much each frequency table is trusted
    /// The current block's number, and the block that last cleared each row.
    epoch: u32,
    s1: Vec<u32>, // [c1]
    s2: Vec<u32>, // [pd]
    s3: Vec<u32>, // [hash]
    s4: Vec<u32>, // [p2]
}

/// Where one decision read the model, kept for the update.
struct Slot {
    ci: [usize; N],
    st: [i32; N_IN],
    w: usize,
    a: usize,
    pm: i32,
}

/// Sets refinement rows to the identity map. `t` must start on a row.
fn apm_init(t: &mut [u16]) {
    for (i, v) in t.iter_mut().enumerate() {
        *v = (squash((i as i32 % 33 - 16) * 128) * 16) as u16;
    }
}

/// Sets frequency rows to "all sixteen equally likely".
fn freq_init(t: &mut [u16]) {
    for (i, v) in t.iter_mut().enumerate() {
        *v = ((i & 15) << (F_BITS - 4)) as u16;
    }
}

/// Maps a run length (1 or more) to one of sixteen buckets.
#[inline(always)]
fn run_bucket(run: u32) -> usize {
    let r = run - 1;
    if r < 8 {
        r as usize
    } else {
        match 31 - r.leading_zeros() {
            3 => 8 + (r >> 2 & 1) as usize,
            4 => 10,
            5 => 11,
            6 => 12,
            7 => 13,
            8 | 9 => 14,
            _ => 15,
        }
    }
}

#[inline(always)]
fn hash(c1: usize, pd: usize) -> usize {
    (((c1 << 8 | pd) as u32).wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize
}

impl Model {
    pub(crate) fn new() -> Self {
        let mut m = Model {
            t: vec![0; T_LEN],
            mix: vec![0; MIX_LEN],
            apm: vec![0; APM_LEN],
            f: vec![0; F_LEN],
            fw: vec![0; FW_SETS * 4],
            epoch: 0,
            s1: vec![0; 256],
            s2: vec![0; 256],
            s3: vec![0; 1 << HASH_BITS],
            s4: vec![0; 256],
        };
        m.reset();
        m
    }

    /// Returns to the starting state; allocates nothing. The large tables
    /// are not cleared here: each row carries the number of the block that
    /// last cleared it, and `prepare` clears a row the first time a block
    /// touches it. So a small block costs little, however large the model.
    pub(crate) fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            for s in [&mut self.s1, &mut self.s2, &mut self.s3, &mut self.s4] {
                s.fill(0);
            }
            self.epoch = 1;
        }
        self.t[..EAGER].fill(FRESH);
        self.mix.fill((1 << 16) / 4);
        self.fw.fill(FW_ONE / 4);
    }

    /// Clears the rows these contexts select, if this block has not used
    /// them yet. Called whenever the contexts change.
    #[inline(always)]
    fn prepare(&mut self, c1: usize, pd: usize, p2: usize, h: usize) {
        let e = self.epoch;
        if self.s1[c1] != e {
            self.s1[c1] = e;
            let r = c1 << 8;
            for base in [A1, B0, B0B] {
                self.t[base + r..base + r + 256].fill(FRESH);
            }
            freq_init(&mut self.f[F1 + c1 * ROWS..F1 + (c1 + 1) * ROWS]);
            let a = APM_A + c1 * 16 * 33;
            apm_init(&mut self.apm[a..a + 16 * 33]);
            let a = APM_B + c1 * 33;
            apm_init(&mut self.apm[a..a + 33]);
        }
        if self.s2[pd] != e {
            self.s2[pd] = e;
            freq_init(&mut self.f[F2 + pd * ROWS..F2 + (pd + 1) * ROWS]);
        }
        if self.s4[p2] != e {
            self.s4[p2] = e;
            freq_init(&mut self.f[F1B + p2 * ROWS..F1B + (p2 + 1) * ROWS]);
        }
        if self.s3[h] != e {
            self.s3[h] = e;
            freq_init(&mut self.f[F3 + h * ROWS..F3 + (h + 1) * ROWS]);
        }
    }

    /// Probability (12 bits, 1..=4095) that the next bit is 1, from the
    /// counters at `ci`, the weight set at `w` and the refinement row at `a`.
    #[inline(always)]
    fn predict(&self, ci: [usize; N], w: usize, a: usize) -> (i32, Slot) {
        let mut s = Slot {
            ci,
            st: [256; N_IN],
            w,
            a,
            pm: 0,
        };
        for (st, &i) in s.st.iter_mut().zip(&ci) {
            *st = stretch((self.t[i] >> 4) as i32);
        }
        let mut dot = 0i64;
        for (w, st) in self.mix[w..w + N_IN].iter().zip(&s.st) {
            dot += *w as i64 * *st as i64;
        }
        s.pm = squash((dot >> 16).clamp(-2047, 2047) as i32).clamp(1, 4095);
        let sp = stretch(s.pm) + 2048;
        let wt = sp & 127;
        s.a = a + (sp >> 7) as usize;
        let pa = (self.apm[s.a] as i32 * (128 - wt) + self.apm[s.a + 1] as i32 * wt) >> 11;
        (((s.pm + 3 * pa + 2) >> 2).clamp(1, 4095), s)
    }

    /// Teaches the model that the bit predicted with `s` was `bit`.
    #[inline(always)]
    fn update(&mut self, s: &Slot, bit: u32, rates: &[u32; N]) {
        // 65535 keeps the counters inside u16 when the bit is 1.
        let target = (bit as i32) * 65535;
        for (&i, &rate) in s.ci.iter().zip(rates) {
            let c = self.t[i] as i32;
            self.t[i] = (c + ((target - c) >> rate)) as u16;
        }
        let err = (((bit as i32) << 12) - s.pm) * 6;
        for (w, st) in self.mix[s.w..s.w + N_IN].iter_mut().zip(&s.st) {
            *w += (st * err + 0x8000) >> 16;
        }
        for a in [s.a, s.a + 1] {
            let c = self.apm[a] as i32;
            self.apm[a] = (c + ((target - c) >> 6)) as u16;
        }
    }

    /// The weighted cumulative counts for the rows at `rows`: entry `i`
    /// is the count of everything below symbol `i`, out of `1 << F_BITS`.
    #[inline(always)]
    fn freqs(&self, rows: &[usize; 4], set: usize) -> [u16; 16] {
        let mut out = [0u16; 16];
        let w = &self.fw[set * 4..set * 4 + 4];
        let [a, b, c, d] = rows.map(|r| &self.f[r..r + 16]);
        for i in 0..16 {
            let m =
                (a[i] as u32 * w[0] + b[i] as u32 * w[1] + c[i] as u32 * w[2] + d[i] as u32 * w[3])
                    >> 12;
            // Shrink a little and add `i`, so every symbol keeps a count.
            out[i] = (m - (m >> 11) + i as u32) as u16;
        }
        out
    }

    /// Teaches the rows at `rows` that the symbol was `sym`, and shifts
    /// trust towards the tables that gave it the most room. Every symbol
    /// keeps a count of at least one, so none ever becomes impossible.
    #[inline(always)]
    fn learn(&mut self, rows: &[usize; 4], set: usize, sym: usize) {
        let w = &mut self.fw[set * 4..set * 4 + 4];
        let mut p = [0u32; 4];
        let mut total = 0u32;
        for k in 0..4 {
            let f = &self.f[rows[k]..rows[k] + 16];
            let hi = if sym == 15 {
                1 << F_BITS
            } else {
                f[sym + 1] as u32
            };
            p[k] = hi - f[sym] as u32;
            total += p[k] * w[k];
        }
        // Each weight moves towards its share of the credit, none falls
        // below a floor, and the set is scaled back to sum to at most one.
        let total = (total >> 12).max(1);
        let mut nw = [0u32; 4];
        let mut sum = 0;
        for k in 0..4 {
            let share = (w[k] * p[k] / total).min(FW_ONE) as i32;
            nw[k] = ((w[k] as i32 + ((share - w[k] as i32) >> FW_RATE)).max(FW_MIN as i32)) as u32;
            sum += nw[k];
        }
        for k in 0..4 {
            w[k] = nw[k] * FW_ONE / sum;
        }
        for (&r, &rate) in rows.iter().zip(&RATE_F) {
            for (i, c) in self.f[r..r + 16].iter_mut().enumerate() {
                let target = i as i32 + if i > sym { (1 << F_BITS) - 16 } else { 0 };
                *c = (*c as i32 + ((target - *c as i32) >> rate)) as u16;
            }
        }
    }
}

// --- range coder -----------------------------------------------------------

const TOP: u32 = 1 << 24;
const BOT: u32 = 1 << 16;

/// One side of the range coder: `low` and `range` bound the interval, and
/// bytes leave whenever its top byte is settled. When the interval gets
/// narrower than `BOT` while straddling a byte boundary, it is cut at the
/// boundary, which costs a little space and needs no carry.
trait Coder {
    /// Codes one bit that is 1 with probability `p` / 4096. The encoder
    /// writes `want` and returns it; the decoder ignores it and returns the
    /// bit it read.
    fn bit(&mut self, p: i32, want: u32) -> u32;
    /// Codes one of sixteen symbols with cumulative counts `f`, likewise.
    fn half(&mut self, f: &[u16; 16], want: usize) -> usize;
}

/// The two ends of symbol `s` in the cumulative counts `f`.
#[inline(always)]
fn span(f: &[u16; 16], s: usize) -> (u32, u32) {
    let hi = if s == 15 {
        1 << F_BITS
    } else {
        f[s + 1] as u32
    };
    (f[s] as u32, hi)
}

struct RangeEnc<'a> {
    low: u32,
    range: u32,
    dst: &'a mut Vec<u8>,
}

impl RangeEnc<'_> {
    #[inline(always)]
    fn settle(&mut self) {
        loop {
            if (self.low ^ self.low.wrapping_add(self.range)) >= TOP {
                if self.range >= BOT {
                    break;
                }
                self.range = self.low.wrapping_neg() & (BOT - 1);
            }
            self.dst.push((self.low >> 24) as u8);
            self.low <<= 8;
            self.range <<= 8;
        }
    }
}

impl Coder for RangeEnc<'_> {
    #[inline(always)]
    fn bit(&mut self, p: i32, want: u32) -> u32 {
        let split = (self.range >> 12) * p as u32;
        if want == 1 {
            self.range = split;
        } else {
            self.low = self.low.wrapping_add(split);
            self.range -= split;
        }
        self.settle();
        want
    }

    #[inline(always)]
    fn half(&mut self, f: &[u16; 16], want: usize) -> usize {
        let r = self.range >> F_BITS;
        let (lo, hi) = span(f, want);
        self.low = self.low.wrapping_add(r * lo);
        self.range = r * (hi - lo);
        self.settle();
        want
    }
}

struct RangeDec<'a> {
    low: u32,
    range: u32,
    code: u32,
    src: std::slice::Iter<'a, u8>,
}

impl RangeDec<'_> {
    /// Past the end of the input the coder reads zeros.
    #[inline(always)]
    fn next(&mut self) -> u32 {
        self.src.next().copied().unwrap_or(0) as u32
    }

    #[inline(always)]
    fn settle(&mut self) {
        loop {
            if (self.low ^ self.low.wrapping_add(self.range)) >= TOP {
                if self.range >= BOT {
                    break;
                }
                self.range = self.low.wrapping_neg() & (BOT - 1);
            }
            self.code = self.code << 8 | self.next();
            self.low <<= 8;
            self.range <<= 8;
        }
    }
}

impl Coder for RangeDec<'_> {
    #[inline(always)]
    fn bit(&mut self, p: i32, _want: u32) -> u32 {
        let split = (self.range >> 12) * p as u32;
        let bit = (self.code.wrapping_sub(self.low) < split) as u32;
        if bit == 1 {
            self.range = split;
        } else {
            self.low = self.low.wrapping_add(split);
            self.range -= split;
        }
        self.settle();
        bit
    }

    #[inline(always)]
    fn half(&mut self, f: &[u16; 16], _want: usize) -> usize {
        let r = self.range >> F_BITS;
        // Forged input can point past the last symbol; treat it as the last.
        let v = (self.code.wrapping_sub(self.low) / r).min((1 << F_BITS) - 1);
        let mut s = 0;
        for &c in &f[1..] {
            s += (c as u32 <= v) as usize;
        }
        let (lo, hi) = span(f, s);
        self.low = self.low.wrapping_add(r * lo);
        self.range = r * (hi - lo);
        self.settle();
        s
    }
}

/// Codes `buf` through `coder`. The encoder reads each byte of `buf`; the
/// decoder writes it. Both follow the same path through the model.
#[inline(always)]
fn code<C: Coder>(m: &mut Model, coder: &mut C, buf: &mut [u8]) {
    m.reset();
    // c1 is the previous byte, pd and p2 the two distinct bytes before the
    // current run, run the length of that run, and ha, hb and hc the recent
    // answers to the three questions.
    let (mut c1, mut pd, mut p2, mut run) = (0usize, 0usize, 0usize, 1u32);
    let (mut ha, mut hb) = (0usize, 0usize);
    let mut h = hash(c1, pd);
    m.prepare(c1, pd, p2, h);
    for b in buf.iter_mut() {
        let c = *b as usize;
        let rb = run_bucket(run);
        let rc = rb.min(3);
        let cp = c1 << 8 | pd;

        // Is it the previous byte again?
        let ci = [
            A0 + (rb << 8 | c1),
            A0B + (rb << 8 | c1),
            A1 + cp,
            A2 + (ha << 2 | rc),
            A3 + (c1 << 4 | (ha & 15)),
        ];
        let (p, s) = m.predict(ci, MIX_A + rb * N_IN, APM_A + (c1 * 16 + rb) * 33);
        let bit = coder.bit(p, (c == c1) as u32);
        m.update(&s, bit, &RATE_A);
        ha = (ha << 1 | bit as usize) & 255;
        if bit == 1 {
            *b = c1 as u8;
            run += 1;
            continue;
        }

        // Is it the byte from before this run?
        let mut p2_keep = false;
        let ci = [B0 + cp, B0B + cp, B1 + pd, B2 + hb, B3 + (rc << 8 | c1)];
        let (p, s) = m.predict(ci, MIX_B + rc * N_IN, APM_B + c1 * 33);
        let bit = coder.bit(p, (c == pd) as u32);
        m.update(&s, bit, &RATE_B);
        hb = (hb << 1 | bit as usize) & 255;
        let sym = if bit == 1 {
            // Swap the two; p2 stays, and the shared step below keeps it.
            p2_keep = true;
            pd
        } else {
            // Spell it out: the high half byte, then the low.
            let ctx = [
                F1 + c1 * ROWS,
                F1B + p2 * ROWS,
                F2 + pd * ROWS,
                F3 + h * ROWS,
            ];
            let hi = coder.half(&m.freqs(&ctx, c1 << 1), c >> 4);
            m.learn(&ctx, c1 << 1, hi);
            let rows = ctx.map(|r| r + (1 + hi) * 16);
            let lo = coder.half(&m.freqs(&rows, c1 << 1 | 1), c & 15);
            m.learn(&rows, c1 << 1 | 1, lo);
            hi << 4 | lo
        };
        *b = sym as u8;
        if !p2_keep {
            p2 = pd;
        }
        pd = c1;
        c1 = sym;
        run = 1;
        h = hash(c1, pd);
        m.prepare(c1, pd, p2, h);
    }
}

/// Appends the coded form of `syms` to `dst`.
fn encode(m: &mut Model, syms: &mut [u8], dst: &mut Vec<u8>) {
    let mut c = RangeEnc {
        low: 0,
        range: u32::MAX,
        dst,
    };
    code(m, &mut c, syms);
    let low = c.low;
    dst.extend_from_slice(&low.to_be_bytes());
}

/// Fills `out` from `src`. Bad input gives wrong bytes, never a panic; the
/// frame checksum catches it.
fn decode(m: &mut Model, src: &[u8], out: &mut [u8]) {
    let mut c = RangeDec {
        low: 0,
        range: u32::MAX,
        code: 0,
        src: src.iter(),
    };
    for _ in 0..4 {
        c.code = c.code << 8 | c.next();
    }
    code(m, &mut c, out);
}

// --- block engine --------------------------------------------------------

/// Compresses blocks with the transform and the coder above.
pub(crate) struct Encoder {
    model: Model,
    bwt: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder {
            model: Model::new(),
            bwt: Vec::new(),
        }
    }

    /// Appends the coded block for `src` to `dst`: the u32 row of each
    /// piece, then the coded transform. Returns false, leaving `dst` as it
    /// was, if the block does not shrink.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        if src.is_empty() || src.len() > bwt::MAX_BLOCK {
            return false;
        }
        self.bwt.resize(src.len(), 0);
        let mut rows = [0u32; 8];
        let rows = &mut rows[..bwt::pieces(src.len()).0];
        bwt::forward(src, &mut self.bwt, rows);
        let start = dst.len();
        for r in rows.iter() {
            dst.extend_from_slice(&r.to_le_bytes());
        }
        encode(&mut self.model, &mut self.bwt, dst);
        if dst.len() - start >= src.len() {
            dst.truncate(start);
            return false;
        }
        true
    }
}

/// Expands blocks made by [`Encoder`].
pub(crate) struct Decoder {
    model: Model,
    bwt: Vec<u8>,
    links: Vec<u32>,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Decoder {
            model: Model::new(),
            bwt: Vec::new(),
            links: Vec::new(),
        }
    }

    /// Decodes the block `src` into `out`, which must be the block's raw
    /// length. Returns false if the block is malformed.
    pub(crate) fn decode(&mut self, out: &mut [u8], src: &[u8]) -> bool {
        if out.is_empty() || out.len() > bwt::MAX_BLOCK {
            return false;
        }
        let k = bwt::pieces(out.len()).0;
        if src.len() < 4 * k {
            return false;
        }
        // No byte costs the coder less than 1/22000 of a byte, so a real
        // block is never this small for its output. Refusing early keeps a
        // few forged bytes from buying seconds of work.
        if out.len() / 32768 > src.len() {
            return false;
        }
        let mut rows = [0u32; 8];
        for (r, b) in rows.iter_mut().zip(src[..4 * k].chunks_exact(4)) {
            *r = u32::from_le_bytes(b.try_into().unwrap());
        }
        self.bwt.resize(out.len(), 0);
        decode(&mut self.model, &src[4 * k..], &mut self.bwt);
        bwt::inverse(&self.bwt, &rows[..k], out, &mut self.links)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    #[test]
    fn stretch_inverts_squash() {
        for p in 1..4095 {
            let back = squash(stretch(p));
            assert!((back - p).abs() <= 40, "p={p} back={back}");
        }
    }

    #[test]
    fn blocks_round_trip() {
        let mut r = Rng::new(31);
        let mut e = Encoder::new();
        let mut d = Decoder::new();
        let mut cases: Vec<Vec<u8>> = vec![vec![7; 50_000], b"abracadabra ".repeat(3000)];
        for _ in 0..40 {
            let n = 1 + r.below(30_000) as usize;
            let alpha = 1 + r.below(40);
            cases.push((0..n).map(|_| r.below(alpha) as u8).collect());
        }
        for s in &cases {
            let mut enc = Vec::new();
            if !e.encode(&mut enc, s) {
                continue;
            }
            let mut out = vec![0; s.len()];
            assert!(d.decode(&mut out, &enc));
            assert_eq!(&out, s);
        }
    }

    #[test]
    fn longest_run_round_trips() {
        // The most compressible input must still pass the size check.
        let s = vec![0u8; 3 << 20];
        let mut enc = Vec::new();
        assert!(Encoder::new().encode(&mut enc, &s));
        let mut out = vec![1; s.len()];
        assert!(Decoder::new().decode(&mut out, &enc));
        assert!(out == s);
        let mut huge = vec![0; 1 << 20];
        assert!(!Decoder::new().decode(&mut huge, &enc[..8]));
    }

    #[test]
    fn garbage_never_panics() {
        let mut r = Rng::new(32);
        let mut e = Encoder::new();
        let mut d = Decoder::new();
        let mut seed = Vec::new();
        assert!(e.encode(&mut seed, &b"hello hello hello world ".repeat(200)));
        for _ in 0..300 {
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                let at = r.below(src.len() as u32) as usize;
                src[at] = r.next() as u8;
            }
            src.truncate(r.below(src.len() as u32 + 1) as usize);
            let mut out = vec![0; 4800];
            let _ = d.decode(&mut out, &src);
        }
    }
}
