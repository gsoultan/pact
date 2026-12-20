//! Keyed hashes of pixel rows and tiles.
//!
//! Each encoder draws a random 128-bit key, so nobody who can put pixels on
//! a screen can aim for a collision: they would have to guess the key. The
//! hash only ever decides what the encoder leaves out (an unchanged tile, a
//! tile the viewer has cached, rows that scrolled); it is never sent.

const P1: u64 = 0x9E37_79B9_7F4A_7C15;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;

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

#[derive(Clone, Copy)]
pub(crate) struct Key(u64, u64);

impl Key {
    /// A key no one outside this process can predict.
    pub(crate) fn random() -> Key {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        let s = RandomState::new();
        let mut a = s.build_hasher();
        a.write_u64(1);
        let mut b = s.build_hasher();
        b.write_u64(2);
        Key(a.finish(), b.finish() | 1)
    }

    /// Hashes one row of 4-byte pixels: four independent lanes of 8 bytes,
    /// so the multiplies overlap.
    #[inline]
    pub(crate) fn row(&self, px: &[u8]) -> H128 {
        let (mut a, mut b, mut c, mut d) = (self.0, self.1, self.0 ^ P3, self.1.rotate_left(17));
        let word = |s: &[u8]| {
            let mut x = [0u8; 8];
            x.copy_from_slice(s);
            u64::from_le_bytes(x) & MASK
        };
        let mut blocks = px.chunks_exact(32);
        for blk in &mut blocks {
            a = (a ^ word(&blk[0..8])).wrapping_mul(P1);
            b = (b ^ word(&blk[8..16])).wrapping_mul(P2);
            c = (c ^ word(&blk[16..24])).wrapping_mul(P1);
            d = (d ^ word(&blk[24..32])).wrapping_mul(P2);
            a ^= a >> 29;
            b ^= b >> 31;
            c ^= c >> 27;
            d ^= d >> 30;
        }
        let mut words = blocks.remainder().chunks_exact(8);
        for w in &mut words {
            a = (a ^ word(w)).wrapping_mul(P3);
            a ^= a >> 29;
        }
        let rest = words.remainder();
        if rest.len() == 4 {
            let w = (u32::from_le_bytes([rest[0], rest[1], rest[2], 0]) as u64) | 1 << 40;
            b = (b ^ w).wrapping_mul(P3);
            b ^= b >> 31;
        }
        let n = px.len() as u64;
        let x = (a ^ n).wrapping_add(c.rotate_left(23)).wrapping_mul(P3) ^ d;
        let y = (b ^ n.rotate_left(32))
            .wrapping_add(d.rotate_left(41))
            .wrapping_mul(P1)
            ^ a;
        H128(fmix(x), fmix(y))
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
