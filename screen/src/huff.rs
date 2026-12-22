//! Huffman codes both sides build from what they have coded so far, for the
//! fast mode: no table is ever sent, and a symbol costs a few instructions
//! where the range coder takes one adaptive bit after another.

/// The most symbols a code has, and the longest a symbol's bits get.
const MAX: usize = 528;
pub(crate) const BITS: u32 = 12;

/// Rebuilding waits for this many symbols at first, then for twice as many
/// each time, up to the last.
const FIRST: u32 = 64;
const LAST: u32 = 8192;

pub(crate) struct Huff {
    n: usize,
    count: [u32; MAX],
    /// A symbol's bits, first one lowest, and above them how many.
    code: [u32; MAX],
    /// The decoder's table: symbol and length by the next `BITS` bits.
    table: Box<[u16; 1 << BITS]>,
    since: u32,
    wait: u32,
}

impl Huff {
    pub(crate) fn new(n: usize) -> Huff {
        let mut h = Huff {
            n: n.min(MAX),
            count: [0; MAX],
            code: [0; MAX],
            table: Box::new([0; 1 << BITS]),
            since: 0,
            wait: FIRST,
        };
        h.clear();
        h
    }

    /// Forgets everything: every symbol is as likely as any other.
    pub(crate) fn clear(&mut self) {
        self.count[..self.n].fill(1);
        self.since = 0;
        self.wait = FIRST;
        self.build();
    }

    /// Forgets everything but that symbols are as likely as `count` says.
    pub(crate) fn clear_to(&mut self, count: impl Fn(usize) -> u32) {
        self.clear();
        for (i, c) in self.count[..self.n].iter_mut().enumerate() {
            *c = count(i).max(1);
        }
        self.build();
    }

    #[inline(always)]
    pub(crate) fn seen(&mut self, s: usize) {
        self.count[s] += 1;
        self.since += 1;
    }

    /// The bits of `s` and how many they are.
    #[inline(always)]
    pub(crate) fn code(&self, s: usize) -> (u32, u32) {
        let c = self.code[s];
        (c & 0xFFFF, c >> 16)
    }

    /// The symbol the bits start with, and how many of them are its own.
    #[inline(always)]
    pub(crate) fn lookup(&self, bits: u32) -> (usize, u32) {
        let e = self.table[bits as usize & ((1 << BITS) - 1)];
        ((e >> 4) as usize, e as u32 & 15)
    }

    /// Builds the codes again if enough was coded since the last time. Both
    /// sides call it at the same points of the stream.
    #[inline]
    pub(crate) fn settle(&mut self) {
        if self.since >= self.wait {
            self.since = 0;
            self.wait = (self.wait * 2).min(LAST);
            self.build();
            for c in &mut self.count[..self.n] {
                *c = (*c).div_ceil(2);
            }
        }
    }

    fn build(&mut self) {
        let n = self.n;
        // Symbols from the rarest to the most common.
        let mut order = [0u32; MAX];
        for (i, o) in order.iter_mut().enumerate().take(n) {
            *o = self.count[i].min((1 << 22) - 1) << 10 | i as u32;
        }
        order[..n].sort_unstable();
        // Moffat and Katajainen's in-place method: weights become parents,
        // then depths.
        let mut a = [0u32; MAX];
        for (d, o) in a.iter_mut().zip(&order[..n]) {
            *d = o >> 10;
        }
        let (mut root, mut leaf) = (0, 0);
        for next in 0..n - 1 {
            let mut w = 0;
            for _ in 0..2 {
                if leaf >= n || (root < next && a[root] < a[leaf]) {
                    w += a[root];
                    a[root] = next as u32;
                    root += 1;
                } else {
                    w += a[leaf];
                    leaf += 1;
                }
            }
            a[next] = w;
        }
        let mut num = [0u32; 64];
        a[n - 2] = 0;
        for next in (0..n - 2).rev() {
            a[next] = a[a[next] as usize] + 1;
        }
        let (mut avail, mut depth, mut next) = (1u32, 0usize, n as i32 - 2);
        let mut left = n as u32;
        while left > 0 {
            let mut used = 0;
            while next >= 0 && a[next as usize] == depth as u32 {
                used += 1;
                next -= 1;
            }
            let leaves = avail - used;
            num[depth.min(63)] += leaves;
            left -= leaves;
            avail = 2 * used;
            depth += 1;
        }
        // No code longer than the table: cut them, then make room by
        // lengthening shorter ones.
        let max = BITS as usize;
        let long: u32 = num[max + 1..].iter().sum();
        num[max] += long;
        num[max + 1..].fill(0);
        let mut sum: u32 = (1..=max).map(|l| num[l] << (max - l)).sum();
        while sum > 1 << max {
            num[max] -= 1;
            if let Some(l) = (1..max).rev().find(|&l| num[l] > 0) {
                num[l] -= 1;
                num[l + 1] += 2;
            }
            sum -= 1;
        }
        // Canonical codes, the most common symbols first and shortest.
        let (mut code, mut i) = (0u32, n);
        for l in 1..=BITS {
            for _ in 0..num[l as usize] {
                i -= 1;
                let s = order[i] & 1023;
                let bits = (code << (32 - l)).reverse_bits();
                self.code[s as usize] = l << 16 | bits;
                let mut at = bits as usize;
                while at < 1 << BITS {
                    self.table[at] = (s << 4 | l) as u16;
                    at += 1 << l;
                }
                code += 1;
            }
            code <<= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_complete_and_limited() {
        for n in [2, 3, 16, 259, MAX] {
            let mut h = Huff::new(n);
            // The steepest counts there are: every code but the limit's
            // would run past it.
            let (mut x, mut y) = (1u32, 1u32);
            for c in &mut h.count[..n] {
                *c = x;
                (x, y) = (y, (x + y).min(1 << 21));
            }
            h.build();
            let mut room = 0;
            for s in 0..n {
                let (bits, len) = h.code(s);
                assert!((1..=BITS).contains(&len));
                room += 1 << (BITS - len);
                assert_eq!(h.lookup(bits), (s, len));
                assert_eq!(h.lookup(bits | (0xFFF << len)), (s, len));
            }
            assert_eq!(room, 1 << BITS);
        }
    }
}
