//! Lossy coding of picture tiles: photos, video, anything with too much
//! detail for the lossless coder to be worth it, and only when the encoder
//! is set up to allow it ([`crate::EncoderConfig::picture_quality`]).
//!
//! The JPEG recipe, coded better: YCbCr with chroma at half resolution, an
//! 8x8 DCT, the JPEG quantisation tables at the chosen quality, and every
//! coefficient coded with the adaptive range coder in contexts of where it
//! is in the block and what came before it.
//!
//! The decoder's reconstruction must equal the encoder's bit for bit, since
//! later tiles are predicted from it. So the transform uses only additions
//! and multiplications of `f32` by constants written out below, in a fixed
//! order, which IEEE 754 makes identical on every machine (no `cos`, no
//! fused multiply-add).

use crate::rc::{Coder, tree};
use crate::tile::Bad;

/// `COS[k][n] = c(k) cos((2n + 1) k pi / 16)`, the orthonormal DCT-II basis.
#[allow(clippy::excessive_precision)]
const COS: [[f32; 8]; 8] = [
    [
        0.353553391,
        0.353553391,
        0.353553391,
        0.353553391,
        0.353553391,
        0.353553391,
        0.353553391,
        0.353553391,
    ],
    [
        0.490392640,
        0.415734806,
        0.277785117,
        0.097545161,
        -0.097545161,
        -0.277785117,
        -0.415734806,
        -0.490392640,
    ],
    [
        0.461939766,
        0.191341716,
        -0.191341716,
        -0.461939766,
        -0.461939766,
        -0.191341716,
        0.191341716,
        0.461939766,
    ],
    [
        0.415734806,
        -0.097545161,
        -0.490392640,
        -0.277785117,
        0.277785117,
        0.490392640,
        0.097545161,
        -0.415734806,
    ],
    [
        0.353553391,
        -0.353553391,
        -0.353553391,
        0.353553391,
        0.353553391,
        -0.353553391,
        -0.353553391,
        0.353553391,
    ],
    [
        0.277785117,
        -0.490392640,
        0.097545161,
        0.415734806,
        -0.415734806,
        -0.097545161,
        0.490392640,
        -0.277785117,
    ],
    [
        0.191341716,
        -0.461939766,
        0.461939766,
        -0.191341716,
        -0.191341716,
        0.461939766,
        -0.461939766,
        0.191341716,
    ],
    [
        0.097545161,
        -0.277785117,
        0.415734806,
        -0.490392640,
        0.490392640,
        -0.415734806,
        0.277785117,
        -0.097545161,
    ],
];

const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const LUMA_Q: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const CHROMA_Q: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// The qualities a picture tile can be sent at, best first; the encoder's
/// setting picks the nearest.
pub(crate) const QUALITIES: [u8; 8] = [95, 90, 85, 80, 70, 60, 50, 40];

/// Probabilities for picture tiles; part of the stream's model.
#[derive(Clone)]
pub(crate) struct PicModel {
    quality: [u16; 8],
    coded: [[u16; 4]; 2],
    last: [[u16; 64]; 2],
    zero: [[u16; 64]; 2],
    class: [[[u16; 16]; 8]; 2],
    dc: [[u16; 16]; 2],
}

impl PicModel {
    pub(crate) fn new() -> PicModel {
        const P: u16 = crate::rc::PROB_INIT;
        PicModel {
            quality: [P; 8],
            coded: [[P; 4]; 2],
            last: [[P; 64]; 2],
            zero: [[P; 64]; 2],
            class: [[[P; 16]; 8]; 2],
            dc: [[P; 16]; 2],
        }
    }
}

/// Working memory for one picture tile, allocated once.
pub(crate) struct PicWork {
    /// Y, Cb, Cr planes, padded to 16 pixels: up to 64x64 luma.
    planes: [[f32; 64 * 64]; 3],
    coefs: [[i32; 64 * 64]; 3],
}

impl PicWork {
    pub(crate) fn new() -> Box<PicWork> {
        Box::new(PicWork {
            planes: [[0.0; 64 * 64]; 3],
            coefs: [[0; 64 * 64]; 3],
        })
    }
}

fn table(base: &[u16; 64], quality: u8) -> [f32; 64] {
    let q = quality.clamp(1, 100) as u32;
    let s = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut t = [0.0; 64];
    for i in 0..64 {
        t[i] = ((base[i] as u32 * s + 50) / 100).clamp(1, 255) as f32;
    }
    t
}

fn fdct(b: &mut [f32; 64]) {
    let mut t = [0.0f32; 64];
    for y in 0..8 {
        for k in 0..8 {
            let mut s = 0.0;
            for n in 0..8 {
                s += COS[k][n] * b[y * 8 + n];
            }
            t[y * 8 + k] = s;
        }
    }
    for x in 0..8 {
        for k in 0..8 {
            let mut s = 0.0;
            for n in 0..8 {
                s += COS[k][n] * t[n * 8 + x];
            }
            b[k * 8 + x] = s;
        }
    }
}

fn idct(b: &mut [f32; 64]) {
    let mut t = [0.0f32; 64];
    for x in 0..8 {
        for n in 0..8 {
            let mut s = 0.0;
            for k in 0..8 {
                s += COS[k][n] * b[k * 8 + x];
            }
            t[n * 8 + x] = s;
        }
    }
    for y in 0..8 {
        for n in 0..8 {
            let mut s = 0.0;
            for k in 0..8 {
                s += COS[k][n] * t[y * 8 + k];
            }
            b[y * 8 + n] = s;
        }
    }
}

/// Codes a signed value as a class (its bit length) and the bits below.
pub(crate) fn code_value<C: Coder>(c: &mut C, probs: &mut [u16; 16], v: i32) -> Result<i32, Bad> {
    let z = if v >= 0 {
        (v as u32) << 1
    } else {
        ((-v) as u32) * 2 - 1
    };
    let k = tree(c, probs, 4, 32 - z.leading_zeros());
    let z = match k {
        0 => 0,
        1 => 1,
        2..=14 => (1 << (k - 1)) | c.direct(z, k - 1),
        _ => return Err(Bad),
    };
    Ok(if z & 1 == 0 {
        (z >> 1) as i32
    } else {
        -(((z + 1) >> 1) as i32)
    })
}

/// Codes a picture tile. In the encoder `px` holds the pixels; in both it
/// ends up holding what the viewer will show.
pub(crate) fn code_picture<C: Coder>(
    c: &mut C,
    m: &mut PicModel,
    wk: &mut PicWork,
    px: &mut [u32],
    w: usize,
    h: usize,
    quality: u8,
) -> Result<(), Bad> {
    let qi = QUALITIES
        .iter()
        .position(|&q| q <= quality)
        .unwrap_or(QUALITIES.len() - 1);
    let qi = tree(c, &mut m.quality, 3, qi as u32) as usize;
    let quality = QUALITIES[qi];
    let (lq, cq) = (table(&LUMA_Q, quality), table(&CHROMA_Q, quality));
    // Padded sizes: whole 8x8 chroma blocks, so 16 luma pixels.
    let (pw, ph) = (w.div_ceil(16) * 16, h.div_ceil(16) * 16);
    let dims = [(pw, ph), (pw / 2, ph / 2), (pw / 2, ph / 2)];

    if C::ENCODER {
        // Colour conversion, edges repeated into the padding.
        for y in 0..ph {
            for x in 0..pw {
                let p = px[y.min(h - 1) * w + x.min(w - 1)];
                let (r, g, b) = (
                    (p >> 16 & 255) as f32,
                    (p >> 8 & 255) as f32,
                    (p & 255) as f32,
                );
                let i = y * pw + x;
                wk.planes[0][i] = 0.299 * r + 0.587 * g + 0.114 * b - 128.0;
                wk.planes[1][i] = -0.168736 * r - 0.331264 * g + 0.5 * b;
                wk.planes[2][i] = 0.5 * r - 0.418688 * g - 0.081312 * b;
            }
        }
        // Chroma at half size, each sample the mean of four.
        for pl in 1..3 {
            let (cw, ch) = dims[pl];
            for y in 0..ch {
                for x in 0..cw {
                    let s = &wk.planes[pl];
                    let i = 2 * y * pw + 2 * x;
                    let v = (s[i] + s[i + 1] + s[i + pw] + s[i + pw + 1]) * 0.25;
                    wk.planes[pl][y * cw + x] = v;
                }
            }
        }
        for pl in 0..3 {
            let (cw, ch) = dims[pl];
            let q = if pl == 0 { &lq } else { &cq };
            let mut blk = 0;
            for by in (0..ch).step_by(8) {
                for bx in (0..cw).step_by(8) {
                    let mut b = [0.0f32; 64];
                    for y in 0..8 {
                        for x in 0..8 {
                            b[y * 8 + x] = wk.planes[pl][(by + y) * cw + bx + x];
                        }
                    }
                    fdct(&mut b);
                    for i in 0..64 {
                        wk.coefs[pl][blk * 64 + i] = (b[i] / q[i]).round() as i32;
                    }
                    blk += 1;
                }
            }
        }
    }

    // The coefficients, block by block, in zigzag order.
    for pl in 0..3 {
        let (cw, ch) = dims[pl];
        let kind = (pl > 0) as usize;
        let blocks = (cw / 8) * (ch / 8);
        let mut dc_prev = 0;
        for blk in 0..blocks {
            let co = &mut wk.coefs[pl][blk * 64..blk * 64 + 64];
            let dc = code_value(c, &mut m.dc[kind], co[0] - dc_prev)? + dc_prev;
            if !(-4096..=4096).contains(&dc) {
                return Err(Bad);
            }
            co[0] = dc;
            dc_prev = dc;
            let last = (1..64)
                .rev()
                .find(|&i| co[ZIGZAG[i] as usize] != 0)
                .unwrap_or(0);
            let any = c.bit(&mut m.coded[kind][0], (last > 0) as u32);
            let last = if any == 1 {
                1 + tree(c, &mut m.last[kind], 6, last.saturating_sub(1) as u32) as usize
            } else {
                0
            };
            if last > 63 {
                return Err(Bad);
            }
            let mut prev = 0usize;
            for i in 1..64 {
                let z = ZIGZAG[i] as usize;
                if i > last {
                    co[z] = 0;
                    continue;
                }
                let v = co[z];
                let nz = if i == last {
                    1
                } else {
                    c.bit(&mut m.zero[kind][i], (v != 0) as u32)
                };
                if nz == 0 {
                    co[z] = 0;
                    prev = 0;
                    continue;
                }
                // Magnitude - 1 by class, in a context of the band and the
                // previous coefficient's size; then the sign.
                let a = v.unsigned_abs().max(1) - 1;
                let band = if i < 3 {
                    0
                } else if i < 10 {
                    1
                } else if i < 28 {
                    2
                } else {
                    3
                };
                let ctx = band * 2 + (prev > 1) as usize;
                let k = tree(c, &mut m.class[kind][ctx], 4, 32 - a.leading_zeros());
                let a = match k {
                    0 => 0,
                    1 => 1,
                    2..=12 => (1 << (k - 1)) | c.direct(a, k - 1),
                    _ => return Err(Bad),
                } + 1;
                let neg = c.direct((v < 0) as u32, 1);
                co[z] = if neg == 1 { -(a as i32) } else { a as i32 };
                prev = a as usize;
            }
        }
    }

    // Reconstruction: what the viewer shows, on both sides.
    for pl in 0..3 {
        let (cw, ch) = dims[pl];
        let q = if pl == 0 { &lq } else { &cq };
        let mut blk = 0;
        for by in (0..ch).step_by(8) {
            for bx in (0..cw).step_by(8) {
                let mut b = [0.0f32; 64];
                for i in 0..64 {
                    b[i] = wk.coefs[pl][blk * 64 + i] as f32 * q[i];
                }
                idct(&mut b);
                for y in 0..8 {
                    for x in 0..8 {
                        wk.planes[pl][(by + y) * cw + bx + x] = b[y * 8 + x];
                    }
                }
                blk += 1;
            }
        }
    }
    let cw = pw / 2;
    for y in 0..h {
        for x in 0..w {
            let yy = wk.planes[0][y * pw + x] + 128.0;
            let ci = (y / 2) * cw + x / 2;
            let (cb, cr) = (wk.planes[1][ci], wk.planes[2][ci]);
            let r = yy + 1.402 * cr;
            let g = yy - 0.344136 * cb - 0.714136 * cr;
            let b = yy + 1.772 * cb;
            let to = |v: f32| v.round().clamp(0.0, 255.0) as u32;
            px[y * w + x] = to(r) << 16 | to(g) << 8 | to(b);
        }
    }
    Ok(())
}
