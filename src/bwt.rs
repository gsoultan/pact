//! The Burrows-Wheeler transform, built from a suffix array.
//!
//! The transform sorts every suffix of a block and outputs the byte before
//! each one. Bytes that share a following context end up next to each other,
//! which is what the context-mixing coder in `cm` models.
//!
//! With `$` a virtual end marker smaller than every byte, row 0 is the suffix
//! `$` and row `r` is the `r`-th smallest suffix. The output is the byte
//! before each row's suffix, with the one row whose suffix is the whole block
//! (it has no byte before it) left out; `primary` is that row's number.

/// A symbol of the string being sorted.
trait Sym: Copy + Ord {
    fn idx(self) -> usize;
}
impl Sym for u8 {
    #[inline(always)]
    fn idx(self) -> usize {
        self as usize
    }
}
impl Sym for u32 {
    #[inline(always)]
    fn idx(self) -> usize {
        self as usize
    }
}

const NONE: u32 = u32::MAX;

/// Suffix array of `s` by induced sorting (SA-IS); symbols are at most
/// `upper`. A shorter suffix sorts before a longer one it prefixes.
fn sa_is<T: Sym>(s: &[T], upper: usize) -> Vec<u32> {
    let n = s.len();
    match n {
        0 => return Vec::new(),
        1 => return vec![0],
        2 => return if s[0] < s[1] { vec![0, 1] } else { vec![1, 0] },
        _ => {}
    }
    let mut sa = vec![NONE; n];
    // ls[i]: suffix i is smaller than suffix i+1 ("S-type").
    let mut ls = vec![false; n];
    for i in (0..n - 1).rev() {
        ls[i] = if s[i] == s[i + 1] {
            ls[i + 1]
        } else {
            s[i] < s[i + 1]
        };
    }
    // Bucket starts for L-type and S-type suffixes of each symbol.
    let mut sum_l = vec![0u32; upper + 2];
    let mut sum_s = vec![0u32; upper + 2];
    for i in 0..n {
        if !ls[i] {
            sum_s[s[i].idx()] += 1;
        } else {
            sum_l[s[i].idx() + 1] += 1;
        }
    }
    for i in 0..=upper {
        sum_s[i] += sum_l[i];
        sum_l[i + 1] += sum_s[i];
    }
    let mut buf = vec![0u32; upper + 2];
    let mut induce = |sa: &mut [u32], lms: &[u32]| {
        sa.fill(NONE);
        buf.copy_from_slice(&sum_s);
        for &d in lms {
            let c = s[d as usize].idx();
            sa[buf[c] as usize] = d;
            buf[c] += 1;
        }
        buf.copy_from_slice(&sum_l);
        let c = s[n - 1].idx();
        sa[buf[c] as usize] = (n - 1) as u32;
        buf[c] += 1;
        for i in 0..n {
            let v = sa[i];
            if v != NONE && v >= 1 && !ls[v as usize - 1] {
                let c = s[v as usize - 1].idx();
                sa[buf[c] as usize] = v - 1;
                buf[c] += 1;
            }
        }
        buf.copy_from_slice(&sum_l);
        for i in (0..n).rev() {
            let v = sa[i];
            if v != NONE && v >= 1 && ls[v as usize - 1] {
                let c = s[v as usize - 1].idx() + 1;
                buf[c] -= 1;
                sa[buf[c] as usize] = v - 1;
            }
        }
    };

    // Left-most S-type positions, in text order.
    let is_lms = |i: usize| i >= 1 && !ls[i - 1] && ls[i];
    let lms: Vec<u32> = (1..n).filter(|&i| is_lms(i)).map(|i| i as u32).collect();
    let m = lms.len();
    induce(&mut sa, &lms);
    if m > 0 {
        let mut lms_map = vec![NONE; n + 1];
        for (k, &p) in lms.iter().enumerate() {
            lms_map[p as usize] = k as u32;
        }
        let mut sorted: Vec<u32> = sa
            .iter()
            .copied()
            .filter(|&v| lms_map[v as usize] != NONE)
            .collect();
        // Name each LMS substring; equal substrings share a name.
        let mut rec_s = vec![0u32; m];
        let mut rec_upper = 0u32;
        for i in 1..m {
            let (mut l, mut r) = (sorted[i - 1] as usize, sorted[i] as usize);
            let end = |p: usize| {
                let k = lms_map[p] as usize + 1;
                if k < m { lms[k] as usize } else { n }
            };
            let (end_l, end_r) = (end(l), end(r));
            let mut same = end_l - l == end_r - r;
            if same {
                while l < end_l && s[l] == s[r] {
                    l += 1;
                    r += 1;
                }
                same = l != n && s[l] == s[r];
            }
            if !same {
                rec_upper += 1;
            }
            rec_s[lms_map[sorted[i] as usize] as usize] = rec_upper;
        }
        drop(lms_map);
        let rec_sa = sa_is(&rec_s, rec_upper as usize);
        for (d, &k) in sorted.iter_mut().zip(&rec_sa) {
            *d = lms[k as usize];
        }
        induce(&mut sa, &sorted);
    }
    sa
}

/// Largest block the transform takes: row numbers must fit in 24 bits.
pub(crate) const MAX_BLOCK: usize = (1 << 24) - 2;

/// Blocks from this size on are inverted in eight pieces, two bytes a step.
const SPLIT_FROM: usize = 1 << 16;

/// How many pieces a block of `n` bytes is inverted in, and their length.
/// The decoder walks the pieces side by side, which hides most of the
/// cache misses that make the inverse transform slow. A block that fits in
/// cache has no need for that. The length is even when there are several
/// pieces, so that each can be walked two bytes at a time.
pub(crate) fn pieces(n: usize) -> (usize, usize) {
    if n < SPLIT_FROM {
        (1, n)
    } else {
        (8, n.div_ceil(16) * 2)
    }
}

/// Writes the transform of `src` to `out` (same length) and, to `rows`, the
/// row at which each piece of the text starts. Rows are in `1..=src.len()`.
pub(crate) fn forward(src: &[u8], out: &mut [u8], rows: &mut [u32]) {
    let n = src.len();
    let (k, seg) = pieces(n);
    debug_assert!(n > 0 && n <= MAX_BLOCK && out.len() == n && rows.len() == k);
    let sa = sa_is(src, 255);
    out[0] = src[n - 1];
    let mut o = 1;
    for (i, &p) in sa.iter().enumerate() {
        let p = p as usize;
        if p % seg == 0 {
            rows[p / seg] = i as u32 + 1;
        }
        if p != 0 {
            out[o] = src[p - 1];
            o += 1;
        }
    }
}

/// How often each byte occurs. Four sets of counters, so that a run does not
/// make every step wait for the one before.
fn histogram(b: &[u8]) -> [u32; 256] {
    let mut h = [[0u32; 256]; 4];
    let quads = b.chunks_exact(4);
    let rest = quads.remainder();
    for q in quads {
        for (h, &c) in h.iter_mut().zip(q) {
            h[c as usize] += 1;
        }
    }
    for &c in rest {
        h[0][c as usize] += 1;
    }
    std::array::from_fn(|i| h[0][i] + h[1][i] + h[2][i] + h[3][i])
}

/// Size of the table that finds a row's first byte.
const FIRST_BITS: u32 = 17;

/// Inverts `forward`, keeping its working memory between blocks.
#[derive(Default)]
pub(crate) struct Inverse {
    links: Vec<u32>,
    pairs: Vec<u32>,
    first: Vec<u8>,
}

impl Inverse {
    /// Fills `out` from the transform `bwt` and its piece rows. Returns
    /// false if a row is out of range. Any other input yields some output
    /// without panicking; the caller's checksum tells good from bad.
    pub(crate) fn run(&mut self, bwt: &[u8], rows: &[u32], out: &mut [u8]) -> bool {
        let n = bwt.len();
        if n == 0 || n > MAX_BLOCK || out.len() != n || rows.len() != pieces(n).0 {
            return false;
        }
        if rows.iter().any(|&r| r == 0 || r as usize > n) {
            return false;
        }
        match rows.try_into() {
            Ok(rows) => self.by_pairs(bwt, rows, out),
            Err(_) => self.by_bytes(bwt, rows[0] as usize, out),
        }
        true
    }

    /// The plain inverse: one byte per step, from row `p`.
    fn by_bytes(&mut self, bwt: &[u8], p: usize, out: &mut [u8]) {
        // First row of each byte in the sorted first column. Rows are 0..=n;
        // row 0 is the marker's, and row p holds it and is not in `bwt`.
        let mut start = [0u32; 256];
        let mut sum = 1;
        for (s, c) in start.iter_mut().zip(histogram(bwt)) {
            *s = sum;
            sum += c;
        }
        // links[x] = (row whose suffix follows x's in the text) << 8 | byte at x.
        self.links.clear();
        self.links.resize(bwt.len() + 1, 0);
        for (j, &c) in bwt.iter().enumerate() {
            let r = j + (j >= p) as usize;
            let x = start[c as usize];
            start[c as usize] += 1;
            self.links[x as usize] = (r as u32) << 8 | c as u32;
        }
        let mut x = p;
        for o in out {
            let e = self.links[x];
            *o = e as u8;
            x = (e >> 8) as usize;
        }
    }

    /// The same for a large block, two bytes per step: each link skips a row
    /// and keeps the byte it skipped. That halves the slow memory reads. A
    /// row's own first byte follows from where the row is, by a small table.
    fn by_pairs(&mut self, bwt: &[u8], rows: &[u32; 8], out: &mut [u8]) {
        let n = bwt.len();
        let p = rows[0] as usize;
        // Where row i's byte is in `bwt`, which leaves row p out.
        let at = |i: usize| i - (i > p) as usize;

        // Rows start[c]..end[c] begin with the byte c.
        let count = histogram(bwt);
        let mut start = [0u32; 256];
        let mut end = [0u32; 256];
        let mut sum = 1;
        for c in 0..256 {
            start[c] = sum;
            sum += count[c];
            end[c] = sum;
        }

        // pairs[a << 8 | b]: how many rows begin with a then b, and from that
        // the first such row. The suffix of one byte has no pair and sorts
        // before the rest of its byte's rows.
        self.pairs.resize(1 << 16, 0);
        let pairs: &mut [u32; 1 << 16] = self.pairs.first_chunk_mut().unwrap();
        pairs.fill(0);
        for b in 0..256 {
            if count[b] > 0 {
                let h = histogram(&bwt[at(start[b] as usize)..at(end[b] as usize)]);
                for (a, h) in h.into_iter().enumerate() {
                    pairs[a << 8 | b] = h;
                }
            }
        }
        let last = bwt[0] as usize;
        for a in 0..256 {
            let mut row = start[a] + (a == last) as u32;
            for e in &mut pairs[a << 8..(a + 1) << 8] {
                row += std::mem::replace(e, row);
            }
        }

        // first[r >> shift]: the first byte of the first row of r's group.
        let mut shift = 0;
        while n >> shift >= 1 << FIRST_BITS {
            shift += 1;
        }
        self.first.resize(1 << FIRST_BITS, 0);
        let first: &mut [u8; 1 << FIRST_BITS] = self.first.first_chunk_mut().unwrap();
        let mut c = 0;
        for (g, f) in first[..=n >> shift].iter_mut().enumerate() {
            while end[c] as usize <= g << shift {
                c += 1;
            }
            *f = c as u8;
        }
        end[255] = u32::MAX; // ends the search below, whatever the row

        // links[x] = (row two bytes after x in the text) << 8 | byte between.
        // The counts match `bwt` whatever it holds, so the two rows cleared
        // here and the pairs fill links[..=n] exactly.
        self.links.resize(self.links.len().max(n + 1), 0);
        let links = &mut self.links[..n + 1];
        links[0] = 0;
        links[start[last] as usize] = 0;
        let (above, below) = bwt.split_at(p);
        for (bytes, row) in [(above, 0), (below, p + 1)] {
            for (j, &b) in bytes.iter().enumerate() {
                let x = start[b as usize] as usize;
                start[b as usize] += 1;
                if x != p {
                    let e = &mut pairs[(bwt[at(x)] as usize) << 8 | b as usize];
                    links[*e as usize] = ((row + j) as u32) << 8 | b as u32;
                    *e += 1;
                }
            }
        }

        // Eight walks, one per piece, interleaved. The last may be short.
        let step = |x: &mut u32, o: &mut [u8], t: usize| {
            let r = *x;
            let mut c = first[(r >> shift) as usize & ((1 << FIRST_BITS) - 1)];
            while end[c as usize] <= r {
                c += 1;
            }
            let l = links[r as usize];
            o[2 * t..2 * t + 2].copy_from_slice(&[c, l as u8]);
            *x = l >> 8;
        };
        let mut x = *rows;
        let mut parts = out.chunks_mut(pieces(n).1);
        let mut o: [&mut [u8]; 8] = std::array::from_fn(|_| parts.next().unwrap_or_default());
        let (whole, short) = (o[0].len() / 2, o[7].len() / 2);
        for t in 0..short {
            for (x, o) in x.iter_mut().zip(&mut o) {
                step(x, o, t);
            }
        }
        for t in short..whole {
            for (x, o) in x[..7].iter_mut().zip(&mut o) {
                step(x, o, t);
            }
        }
        if n % 2 == 1 {
            out[n - 1] = last as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    fn naive_sa(s: &[u8]) -> Vec<u32> {
        let mut v: Vec<u32> = (0..s.len() as u32).collect();
        v.sort_by(|&a, &b| s[a as usize..].cmp(&s[b as usize..]));
        v
    }

    #[test]
    fn suffix_array_matches_naive() {
        let mut r = Rng::new(21);
        for round in 0..3000 {
            let n = r.below(if round % 10 == 0 { 600 } else { 40 }) as usize;
            let alpha = 1 + r.below(4);
            let s: Vec<u8> = (0..n).map(|_| r.below(alpha) as u8).collect();
            assert_eq!(sa_is(&s, 255), naive_sa(&s), "{s:?}");
        }
    }

    #[test]
    fn transform_inverts() {
        let mut r = Rng::new(22);
        let mut inv = Inverse::default();
        let mut cases: Vec<Vec<u8>> = vec![
            b"a".to_vec(),
            b"banana".to_vec(),
            vec![0; 1000],
            vec![255; 3],
            vec![9; SPLIT_FROM - 1],
            vec![9; SPLIT_FROM],
            vec![9; SPLIT_FROM + 1],
        ];
        // Odd and even sizes around the split, and one past the size where
        // the first-byte table groups rows.
        for n in [0, 1, 2, 7, 14, 15, 16, 17, 31, 40_001, 140_000] {
            let alpha = 1 + r.below(256);
            cases.push((0..SPLIT_FROM + n).map(|_| r.below(alpha) as u8).collect());
        }
        cases.push(b"the quick brown fox jumps over the lazy dog. ".repeat(500));
        for i in 0..300 {
            let n = 1 + r.below(if i % 4 == 0 { 9000 } else { 2000 }) as usize;
            let alpha = 1 + r.below(256);
            cases.push((0..n).map(|_| r.below(alpha) as u8).collect());
        }
        for s in &cases {
            let mut t = vec![0; s.len()];
            let mut rows = vec![0; pieces(s.len()).0];
            forward(s, &mut t, &mut rows);
            let mut back = vec![0; s.len()];
            assert!(inv.run(&t, &rows, &mut back));
            assert_eq!(&back, s);
        }
    }

    #[test]
    fn bad_rows_are_refused_and_garbage_is_safe() {
        let mut r = Rng::new(23);
        let mut inv = Inverse::default();
        for n in [100usize, SPLIT_FROM, SPLIT_FROM + 5001] {
            let k = pieces(n).0;
            let mut out = vec![0; n];
            let t: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
            assert!(!inv.run(&t, &vec![0; k], &mut out));
            assert!(!inv.run(&t, &vec![n as u32 + 1; k], &mut out));
            assert!(!inv.run(&t, &[1], &mut out) || k == 1);
            assert!(!inv.run(&t, &[], &mut out));
            for _ in 0..50 {
                let rows: Vec<u32> = (0..k).map(|_| 1 + r.below(n as u32)).collect();
                assert!(inv.run(&t, &rows, &mut out));
            }
        }
    }
}
