//! A context-mixing coder for Burrows-Wheeler output.
//!
//! Each byte is coded as eight binary decisions. For every decision several
//! small models, each looking at a different context (the previous bytes and
//! how long the current run is), give the probability of a 1. A mixer
//! combines them with weights it learns as it goes, two secondary estimators
//! refine the result, and a binary arithmetic coder turns the probability
//! into bits. The decoder runs the same models, so it follows every step.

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

/// Reciprocals for the counters' step: about 65536 / (n + 1.5).
static RECIP: [u32; 1024] = {
    let mut t = [0u32; 1024];
    let mut i = 0;
    while i < 1024 {
        t[i] = (131072 / (2 * i + 3)) as u32;
        i += 1;
    }
    t
};

/// How many observations each table's counters remember; a low limit keeps
/// a counter quick to follow change.
const LIM: [u32; 6] = [30, 4, 60, 14, 10, 14];

/// Moves a counter towards `bit`. The top 22 bits hold the probability of
/// a 1 and the low 10 how many bits it has seen, so a new counter learns
/// fast and an old one settles.
#[inline(always)]
fn count(c: &mut u32, bit: u32, limit: u32) {
    let n = *c & 1023;
    let p = (*c >> 10) as i64;
    let target = (bit as i64) * ((1 << 22) - 1);
    let p = p + (((target - p) * RECIP[n as usize] as i64) >> 16);
    *c = (p as u32) << 10 | (n + (n < limit) as u32);
}

// --- model ---------------------------------------------------------------

/// Mixer inputs: six table predictions, two repeat guesses and a constant.
const N_IN: usize = 9;
const HASH_BITS: u32 = 14;
const RUN_BUCKETS: usize = 8;
const MIX_SETS: usize = 4 * 256;
const APM2_CTX: usize = RUN_BUCKETS * 256;

/// The adaptive state both ends keep in step. About 24 MB.
pub(crate) struct Model {
    t0: Vec<u32>,  // [node]
    t1a: Vec<u32>, // [c1][node], fast
    t1b: Vec<u32>, // [c1][node], slow
    t2: Vec<u32>,  // [c2][node]
    t3: Vec<u32>,  // [run][c1][node]
    t4: Vec<u32>,  // [hash(c1, c2)][node]
    mt: Vec<u32>,  // [which][run][bit position][expected bit]
    mix: Vec<i32>, // [run][node][N_IN]
    apm1: Vec<u16>,
    apm2: Vec<u16>,
    /// The current block's number, and the block that last cleared each row.
    epoch: u32,
    s1: Vec<u32>, // [c1]: t1a, t1b, apm1
    s2: Vec<u32>, // [c2]: t2
    s3: Vec<u32>, // [run][c1]: t3
    s4: Vec<u32>, // [hash]: t4
}

/// Where one binary decision reads and writes the model.
struct Slot {
    i0: usize,
    i1: usize,
    i2: usize,
    i3: usize,
    i4: usize,
    m2: usize,
    m3: usize,
    w: usize,
    a1: usize,
    a2: usize,
    st: [i32; N_IN],
    pm: i32,
}

/// A counter that has seen nothing: probability one half.
const FRESH: u32 = 1 << 31;

/// Sets refinement rows to the identity map. `t` must start on a row.
fn apm_init(t: &mut [u16]) {
    for (i, v) in t.iter_mut().enumerate() {
        *v = (squash((i as i32 % 33 - 16) * 128) * 16) as u16;
    }
}

/// Maps a run length to one of eight buckets.
#[inline(always)]
fn run_bucket(run: u32) -> usize {
    if run < 4 {
        run as usize
    } else {
        (4 + (31 - run.leading_zeros()) - 2).min(7) as usize
    }
}

impl Model {
    pub(crate) fn new() -> Self {
        let mut m = Model {
            t0: vec![0; 256],
            t1a: vec![0; 1 << 16],
            t1b: vec![0; 1 << 16],
            t2: vec![0; 1 << 16],
            t3: vec![0; RUN_BUCKETS << 16],
            t4: vec![0; 1 << (HASH_BITS + 8)],
            mt: vec![0; 512],
            mix: vec![0; MIX_SETS * N_IN],
            apm1: vec![0; 65536 * 33],
            apm2: vec![0; APM2_CTX * 33],
            epoch: 0,
            s1: vec![0; 256],
            s2: vec![0; 256],
            s3: vec![0; RUN_BUCKETS << 8],
            s4: vec![0; 1 << HASH_BITS],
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
        self.t0.fill(FRESH);
        self.mt.fill(FRESH);
        self.mix.fill((1 << 16) / 4);
        apm_init(&mut self.apm2);
    }

    /// Clears the rows this byte's contexts select, if this block has not
    /// used them yet.
    #[inline(always)]
    fn prepare(&mut self, x: &Parts) {
        let e = self.epoch;
        if self.s1[x.c1] != e {
            self.s1[x.c1] = e;
            let r = x.c1 << 8;
            self.t1a[r..r + 256].fill(FRESH);
            self.t1b[r..r + 256].fill(FRESH);
            apm_init(&mut self.apm1[r * 33..(r + 256) * 33]);
        }
        if self.s2[x.c2] != e {
            self.s2[x.c2] = e;
            self.t2[x.base2..x.base2 + 256].fill(FRESH);
        }
        let r = x.rb << 8 | x.c1;
        if self.s3[r] != e {
            self.s3[r] = e;
            self.t3[r << 8..(r + 1) << 8].fill(FRESH);
        }
        if self.s4[x.h] != e {
            self.s4[x.h] = e;
            self.t4[x.h << 8..(x.h + 1) << 8].fill(FRESH);
        }
    }

    /// Probability (12 bits, 1..=4095) that the next bit is 1.
    #[inline(always)]
    fn predict(&self, x: &Parts, node: usize) -> (i32, Slot) {
        let Parts {
            c1,
            rb,
            h,
            base2,
            c2,
            c3,
        } = *x;
        let i1 = c1 << 8 | node;
        let mut s = Slot {
            i0: node,
            i1,
            i2: base2 | node,
            i3: rb << 16 | i1,
            i4: h << 8 | node,
            m2: usize::MAX,
            m3: usize::MAX,
            w: (rb.min(3) << 8 | node) * N_IN,
            a1: 0,
            a2: 0,
            st: [0; N_IN],
            pm: 0,
        };
        s.st = [
            stretch((self.t0[s.i0] >> 20) as i32),
            stretch((self.t1a[s.i1] >> 20) as i32),
            stretch((self.t1b[s.i1] >> 20) as i32),
            stretch((self.t2[s.i2] >> 20) as i32),
            stretch((self.t3[s.i3] >> 20) as i32),
            stretch((self.t4[s.i4] >> 20) as i32),
            0,
            0,
            256,
        ];
        // If the bits so far agree with an older byte, guess its next bit.
        let pos = (usize::BITS - 1 - node.leading_zeros()) as usize;
        for (k, c) in [(0usize, c2), (1, c3)] {
            if (c | 256) >> (8 - pos) == node {
                let e = (c >> (7 - pos)) & 1;
                let i = k << 8 | rb << 4 | pos << 1 | e;
                s.st[6 + k] = stretch((self.mt[i] >> 20) as i32);
                if k == 0 { s.m2 = i } else { s.m3 = i }
            }
        }
        let w = &self.mix[s.w..s.w + N_IN];
        let mut dot = 0i64;
        for (w, st) in w.iter().zip(&s.st) {
            dot += *w as i64 * *st as i64;
        }
        s.pm = squash((dot >> 16).clamp(-2047, 2047) as i32).clamp(1, 4095);
        // Secondary estimation: refine by the previous byte and by the run.
        let sp = stretch(s.pm) + 2048;
        let (lo, wt) = ((sp >> 7) as usize, sp & 127);
        s.a1 = i1 * 33 + lo;
        s.a2 = (rb << 8 | node) * 33 + lo;
        let p1 = (self.apm1[s.a1] as i32 * (128 - wt) + self.apm1[s.a1 + 1] as i32 * wt) >> 11;
        let p2 = (self.apm2[s.a2] as i32 * (128 - wt) + self.apm2[s.a2 + 1] as i32 * wt) >> 11;
        let p = (2 * s.pm + 3 * p1 + 3 * p2 + 4) >> 3;
        (p.clamp(1, 4095), s)
    }

    /// Teaches the model that the bit predicted with `s` was `bit`.
    #[inline(always)]
    fn update(&mut self, s: &Slot, bit: u32) {
        let target = (bit as i32) << 16;
        #[inline(always)]
        fn adapt(c: &mut u16, target: i32, rate: u32) {
            *c = (*c as i32 + ((target - *c as i32) >> rate)) as u16;
        }
        count(&mut self.t0[s.i0], bit, LIM[0]);
        count(&mut self.t1a[s.i1], bit, LIM[1]);
        count(&mut self.t1b[s.i1], bit, LIM[2]);
        count(&mut self.t2[s.i2], bit, LIM[3]);
        count(&mut self.t3[s.i3], bit, LIM[4]);
        count(&mut self.t4[s.i4], bit, LIM[5]);

        for i in [s.m2, s.m3] {
            if i != usize::MAX {
                count(&mut self.mt[i], bit, 255);
            }
        }
        let err = (((bit as i32) << 12) - s.pm) * 6;
        let w = &mut self.mix[s.w..s.w + N_IN];
        for (w, st) in w.iter_mut().zip(&s.st) {
            *w += (st * err + 0x8000) >> 16;
        }
        for (t, a) in [(&mut self.apm1, s.a1), (&mut self.apm2, s.a2)] {
            adapt(&mut t[a], target - bit as i32, 6);
            adapt(&mut t[a + 1], target - bit as i32, 6);
        }
    }
}

/// What the models read for one byte, worked out once per byte.
#[derive(Clone, Copy)]
struct Parts {
    c1: usize,
    rb: usize,
    h: usize,
    base2: usize,
    c2: usize,
    c3: usize,
}

/// The context carried from byte to byte.
struct Ctx {
    c1: usize,
    c2: usize,
    c3: usize,
    run: u32,
}

impl Ctx {
    fn new() -> Self {
        Ctx {
            c1: 0,
            c2: 0,
            c3: 0,
            run: 0,
        }
    }
    #[inline(always)]
    fn parts(&self) -> Parts {
        let k2 = (self.c2 << 8 | self.c1) as u32;
        let h = k2.wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS);
        Parts {
            c1: self.c1,
            rb: run_bucket(self.run),
            h: h as usize,
            base2: self.c2 << 8,
            c2: self.c2,
            c3: self.c3,
        }
    }
    #[inline(always)]
    fn push(&mut self, c: usize) {
        self.run = if c == self.c1 { self.run + 1 } else { 0 };
        self.c3 = self.c2;
        self.c2 = self.c1;
        self.c1 = c;
    }
}

// --- arithmetic coder ----------------------------------------------------

/// Appends the coded form of `syms` to `dst`.
pub(crate) fn encode(m: &mut Model, syms: &[u8], dst: &mut Vec<u8>) {
    m.reset();
    let (mut x1, mut x2) = (0u32, u32::MAX);
    let mut ctx = Ctx::new();
    for &c in syms {
        let parts = ctx.parts();
        m.prepare(&parts);
        let mut node = 1usize;
        for k in (0..8).rev() {
            let bit = (c as u32 >> k) & 1;
            let (p, slot) = m.predict(&parts, node);
            let mid = x1 + ((x2 - x1) >> 12) * p as u32;
            if bit == 1 {
                x2 = mid;
            } else {
                x1 = mid + 1;
            }
            m.update(&slot, bit);
            node = node << 1 | bit as usize;
            while (x1 ^ x2) & 0xFF00_0000 == 0 {
                dst.push((x2 >> 24) as u8);
                x1 <<= 8;
                x2 = x2 << 8 | 255;
            }
        }
        ctx.push(c as usize);
    }
    dst.extend_from_slice(&x1.to_be_bytes());
}

/// Fills `out` from `src`. Bad input gives wrong bytes, never a panic; the
/// frame checksum catches it.
pub(crate) fn decode(m: &mut Model, src: &[u8], out: &mut [u8]) {
    m.reset();
    let mut input = src.iter().copied();
    let mut next = move || input.next().unwrap_or(0) as u32;
    let (mut x1, mut x2) = (0u32, u32::MAX);
    let mut x = 0u32;
    for _ in 0..4 {
        x = x << 8 | next();
    }
    let mut ctx = Ctx::new();
    for o in out.iter_mut() {
        let parts = ctx.parts();
        m.prepare(&parts);
        let mut node = 1usize;
        for _ in 0..8 {
            let (p, slot) = m.predict(&parts, node);
            let mid = x1 + ((x2 - x1) >> 12) * p as u32;
            let bit = (x <= mid) as u32;
            if bit == 1 {
                x2 = mid;
            } else {
                x1 = mid + 1;
            }
            m.update(&slot, bit);
            node = node << 1 | bit as usize;
            while (x1 ^ x2) & 0xFF00_0000 == 0 {
                x1 <<= 8;
                x2 = x2 << 8 | 255;
                x = x << 8 | next();
            }
        }
        let c = node & 255;
        *o = c as u8;
        ctx.push(c);
    }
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

    /// Appends the coded block for `src` to `dst`: the u32 primary row, then
    /// the coded transform. Returns false, leaving `dst` as it was, if the
    /// block does not shrink.
    pub(crate) fn encode(&mut self, dst: &mut Vec<u8>, src: &[u8]) -> bool {
        if src.is_empty() || src.len() > bwt::MAX_BLOCK {
            return false;
        }
        self.bwt.resize(src.len(), 0);
        let primary = bwt::forward(src, &mut self.bwt);
        let start = dst.len();
        dst.extend_from_slice(&primary.to_le_bytes());
        encode(&mut self.model, &self.bwt, dst);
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
        if src.len() < 4 || out.is_empty() || out.len() > bwt::MAX_BLOCK {
            return false;
        }
        // No bit costs the coder less than 1/2840 of a bit, so a real block
        // is never this small for its output. Refusing early keeps a few
        // forged bytes from buying seconds of work.
        if out.len() / 4096 > src.len() {
            return false;
        }
        let primary = u32::from_le_bytes(src[..4].try_into().unwrap());
        self.bwt.resize(out.len(), 0);
        decode(&mut self.model, &src[4..], &mut self.bwt);
        bwt::inverse(&self.bwt, primary, out, &mut self.links)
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
