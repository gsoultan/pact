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

/// How many pieces a block of `n` bytes is inverted in, and their length.
/// The decoder walks the pieces side by side, which hides most of the
/// cache misses that make the inverse transform slow.
pub(crate) fn pieces(n: usize) -> (usize, usize) {
    let k = if n < 4096 { 1 } else { 8 };
    (k, n.div_ceil(k))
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

/// Inverts `forward`: fills `out` from the transform `bwt` and its piece
/// rows. `links` is scratch space the caller keeps between calls. Returns
/// false if a row is out of range. Any other input yields some output
/// without panicking; the caller's checksum tells good from bad.
pub(crate) fn inverse(bwt: &[u8], rows: &[u32], out: &mut [u8], links: &mut Vec<u32>) -> bool {
    let n = bwt.len();
    if n == 0 || n > MAX_BLOCK || out.len() != n {
        return false;
    }
    let (k, seg) = pieces(n);
    if rows.len() != k || rows.iter().any(|&r| r == 0 || r as usize > n) {
        return false;
    }
    let p = rows[0] as usize;
    // Rows are 0..=n; row p holds the end marker and is not in `bwt`.
    let mut count = [0u32; 256];
    for &c in bwt {
        count[c as usize] += 1;
    }
    // First row of each byte in the sorted first column; row 0 is the marker.
    let mut start = [0u32; 256];
    let mut sum = 1u32;
    for (s, &c) in start.iter_mut().zip(&count) {
        *s = sum;
        sum += c;
    }
    // links[x] = (row whose suffix follows x's in the text) << 8 | byte at x.
    links.clear();
    links.resize(n + 1, 0);
    for (j, &c) in bwt.iter().enumerate() {
        let r = if j < p { j } else { j + 1 };
        let x = start[c as usize];
        start[c as usize] += 1;
        links[x as usize] = (r as u32) << 8 | c as u32;
    }
    if k == 1 {
        let mut x = p;
        for o in out.iter_mut() {
            let e = links[x];
            *o = e as u8;
            x = (e >> 8) as usize;
        }
        return true;
    }
    // Eight walks, one per piece, interleaved. The last piece may be short.
    let mut x = [0usize; 8];
    for (x, &r) in x.iter_mut().zip(rows) {
        *x = r as usize;
    }
    let last = n - 7 * seg;
    let (head, tail) = out.split_at_mut(7 * seg);
    for t in 0..last {
        for (i, x) in x[..7].iter_mut().enumerate() {
            let e = links[*x];
            head[i * seg + t] = e as u8;
            *x = (e >> 8) as usize;
        }
        let e = links[x[7]];
        tail[t] = e as u8;
        x[7] = (e >> 8) as usize;
    }
    for t in last..seg {
        for (i, x) in x[..7].iter_mut().enumerate() {
            let e = links[*x];
            head[i * seg + t] = e as u8;
            *x = (e >> 8) as usize;
        }
    }
    true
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
        let mut links = Vec::new();
        let mut cases: Vec<Vec<u8>> = vec![
            b"a".to_vec(),
            b"banana".to_vec(),
            vec![0; 1000],
            vec![255; 3],
            vec![9; 4096],
            vec![9; 4097],
        ];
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
            assert!(inverse(&t, &rows, &mut back, &mut links));
            assert_eq!(&back, s);
        }
    }

    #[test]
    fn bad_rows_are_refused_and_garbage_is_safe() {
        let mut r = Rng::new(23);
        let mut links = Vec::new();
        for n in [100usize, 5000] {
            let k = pieces(n).0;
            let mut out = vec![0; n];
            let t: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
            assert!(!inverse(&t, &vec![0; k], &mut out, &mut links));
            assert!(!inverse(&t, &vec![n as u32 + 1; k], &mut out, &mut links));
            assert!(!inverse(&t, &[1], &mut out, &mut links) || k == 1);
            for _ in 0..50 {
                let rows: Vec<u32> = (0..k).map(|_| 1 + r.below(n as u32)).collect();
                assert!(inverse(&t, &rows, &mut out, &mut links));
            }
        }
    }
}
