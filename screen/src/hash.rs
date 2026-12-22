//! Keyed hashes of pixel rows and tiles.
//!
//! Each encoder draws a random 128-bit key, so nobody who can put pixels on
//! a screen can aim for a collision: they would have to guess the key. The
//! hash only ever decides what the encoder leaves out (an unchanged tile, a
//! tile the viewer has cached, rows that scrolled); it is never sent.

const P1: u64 = 0x9E37_79B9_7F4A_7C15;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;

/// The fourth byte of every pixel is padding that capture APIs fill as they
/// like; it is not part of the picture.
const MASK: u64 = 0x00FF_FFFF_00FF_FFFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct H128(pub u64, pub u64);

#[inline]
fn fmix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    x = x.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    x ^ (x >> 33)
}

/// Pairs of pixels in the widest row of a tile, and how far apart the two
/// hashes of a row take their secrets.
const PAIRS: usize = 32;
const SHIFT: usize = 8;
/// Two numbers of 31 bits.
const HALVES: u64 = 0x7FFF_FFFF_7FFF_FFFF;

pub(crate) struct Key(u64, u64, [u64; PAIRS + SHIFT]);

impl Key {
    /// A key no one outside this process can predict.
    pub(crate) fn random() -> Key {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        let s = RandomState::new();
        let draw = |i: u64| {
            let mut h = s.build_hasher();
            h.write_u64(i);
            h.finish()
        };
        let mut secret = [0; PAIRS + SHIFT];
        for (i, k) in secret.iter_mut().enumerate() {
            // Adding a 24-bit pixel to each half cannot carry into the other.
            *k = draw(3 + i as u64) & HALVES;
        }
        Key(draw(1), draw(2) | 1, secret)
    }

    /// Hashes one row of up to 64 four-byte pixels with NH, the hash inside
    /// UMAC, twice: the sum of the products of keyed pixel pairs. Whatever
    /// two rows of the same width hold, the chance over the keys that they
    /// collide is about 2^-62. Its 32-bit multiplies are ones a compiler
    /// makes SIMD of, on any x86-64 or ARM64.
    #[inline]
    pub(crate) fn row(&self, px: &[u8]) -> H128 {
        match px.try_into() {
            Ok(px) => self.nh(px),
            Err(_) => {
                let mut full = [0; PAIRS * 8];
                let n = px.len().min(full.len());
                full[..n].copy_from_slice(&px[..n]);
                self.nh(&full)
            }
        }
    }

    #[inline(always)]
    fn nh(&self, px: &[u8; PAIRS * 8]) -> H128 {
        let (mut a, mut b) = (0u64, 0u64);
        for i in 0..PAIRS {
            let mut p = [0; 8];
            p.copy_from_slice(&px[i * 8..i * 8 + 8]);
            let x = u64::from_le_bytes(p) & MASK;
            let (v, w) = (x + self.2[i], x + self.2[i + SHIFT]);
            a = a.wrapping_add((v & 0xFFFF_FFFF) * (v >> 32));
            b = b.wrapping_add((w & 0xFFFF_FFFF) * (w >> 32));
        }
        H128(fmix(a ^ self.0), fmix(b ^ self.1))
    }

    /// Hashes a tile from its rows' hashes and its size.
    pub(crate) fn tile(&self, rows: &[H128], w: usize, h: usize) -> H128 {
        let mut a = self.0 ^ ((w as u64) << 32 | h as u64);
        let mut b = self.1;
        for r in rows {
            a = (a ^ r.0).wrapping_mul(P1).rotate_left(31);
            b = (b ^ r.1).wrapping_mul(P2).rotate_left(27);
        }
        H128(fmix(a), fmix(b ^ a))
    }
}
