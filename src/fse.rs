//! Table-based asymmetric numeral system coding (tANS), the entropy stage of
//! pact's LZ engine.
//!
//! A table of `1 << table_log` states codes symbols below 256. Its header is
//! the normalised count of each symbol; both ends build the same tables from
//! it. Literals use four independent streams so the decoder can run them in
//! parallel; sequences interleave three tables in one stream (see `lz`).

use crate::Error;
#[cfg(test)]
use crate::bitio::BackBits;
use crate::bitio::BitWriter;
use crate::varint;

pub(crate) const MIN_TABLE_LOG: u32 = 5;

/// Scales counts to sum to `1 << table_log`, keeping every present symbol at
/// least 1.
fn normalize(counts: &[u32], total: u32, table_log: u32, norm: &mut Vec<u16>) {
    let size = 1u32 << table_log;
    norm.clear();
    norm.resize(counts.len(), 0);
    let mut sum = 0u32;
    let (mut largest, mut largest_val) = (0usize, 0u32);
    for (s, &c) in counts.iter().enumerate() {
        if c == 0 {
            continue;
        }
        let n = ((c as u64 * size as u64) / total as u64).max(1) as u32;
        norm[s] = n as u16;
        sum += n;
        if c > largest_val {
            largest = s;
            largest_val = c;
        }
    }
    while sum != size {
        if sum < size {
            norm[largest] += (size - sum) as u16;
            break;
        }
        // Too many: take from the biggest entry that can spare it.
        let over = sum - size;
        let mut best = usize::MAX;
        for (s, &n) in norm.iter().enumerate() {
            if n > 1 && (best == usize::MAX || n > norm[best]) {
                best = s;
            }
        }
        let take = (norm[best] as u32 - 1).min(over);
        norm[best] -= take as u16;
        sum -= take;
    }
}

fn choose_table_log(n: usize, max_log: u32) -> u32 {
    let l = usize::BITS - n.leading_zeros();
    l.clamp(MIN_TABLE_LOG, max_log.max(MIN_TABLE_LOG))
}

fn spread(norm: &[u16], table_log: u32, table: &mut Vec<u8>) {
    let size = 1usize << table_log;
    let mask = size - 1;
    let step = (size >> 1) + (size >> 3) + 3;
    table.clear();
    table.resize(size, 0);
    let mut pos = 0;
    for (s, &n) in norm.iter().enumerate() {
        for _ in 0..n {
            table[pos] = s as u8;
            pos = (pos + step) & mask;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct EncSym {
    delta_nb_bits: u32,
    delta_find_state: i32,
}

/// Encoding tables for one alphabet. Reuse one to keep its buffers.
pub(crate) struct EncTable {
    pub(crate) table_log: u32,
    state_table: Vec<u16>,
    sym_tt: [EncSym; 256],
    norm: Vec<u16>,
    spread: Vec<u8>,
}

impl Default for EncTable {
    fn default() -> Self {
        EncTable {
            table_log: MIN_TABLE_LOG,
            state_table: Vec::new(),
            sym_tt: [EncSym::default(); 256],
            norm: Vec::new(),
            spread: Vec::new(),
        }
    }
}

impl EncTable {
    /// Builds tables for `counts`, which sum to `total` (at least 1).
    pub(crate) fn build(&mut self, counts: &[u32; 256], total: usize, max_log: u32) {
        let max_sym = counts.iter().rposition(|&c| c > 0).unwrap_or(0);
        let tl = choose_table_log(total, max_log);
        self.table_log = tl;
        normalize(&counts[..=max_sym], total as u32, tl, &mut self.norm);
        let size = 1usize << tl;
        spread(&self.norm, tl, &mut self.spread);
        let mut next = [0u32; 256];
        let mut cumul = 0u32;
        for (s, &n) in self.norm.iter().enumerate() {
            next[s] = cumul;
            cumul += n as u32;
        }
        self.state_table.clear();
        self.state_table.resize(size, 0);
        for u in 0..size {
            let s = self.spread[u] as usize;
            self.state_table[next[s] as usize] = (size + u) as u16;
            next[s] += 1;
        }
        for (s, &n) in self.norm.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let n = n as u32;
            let max_bits_out = if n > 1 {
                tl - (31 - (n - 1).leading_zeros())
            } else {
                tl
            };
            self.sym_tt[s] = EncSym {
                delta_nb_bits: (max_bits_out << 16).wrapping_sub(n << max_bits_out),
                // next[s] now holds cumul[s] + n.
                delta_find_state: next[s] as i32 - 2 * n as i32,
            };
        }
    }

    /// Writes the table header: table log, max symbol, varint counts.
    pub(crate) fn write_header(&self, dst: &mut Vec<u8>) {
        dst.push(self.table_log as u8);
        dst.push((self.norm.len() - 1) as u8);
        for &n in &self.norm {
            varint::put(dst, n as u64);
        }
    }

    #[inline(always)]
    pub(crate) fn start(&self) -> u32 {
        1 << self.table_log
    }

    /// Codes `sym` from state `st`, writing the bits the decoder will read.
    #[inline(always)]
    pub(crate) fn put(&self, st: &mut u32, sym: u8, w: &mut BitWriter) {
        let tt = self.sym_tt[sym as usize];
        let nb = st.wrapping_add(tt.delta_nb_bits) >> 16;
        w.write(*st & ((1 << nb) - 1), nb);
        *st = self.state_table[((*st >> nb) as i32 + tt.delta_find_state) as usize] as u32;
    }

    /// Writes the final state, which the decoder reads first.
    #[inline(always)]
    pub(crate) fn finish(&self, st: u32, w: &mut BitWriter) {
        w.write(st - self.start(), self.table_log);
    }
}

/// Reads a table header into `norm`, returning the table log and bytes used.
pub(crate) fn read_header(
    src: &[u8],
    max_log: u32,
    norm: &mut Vec<u16>,
) -> Result<(u32, usize), Error> {
    if src.len() < 2 {
        return Err(Error::Corrupt);
    }
    let tl = src[0] as u32;
    if !(MIN_TABLE_LOG..=max_log).contains(&tl) {
        return Err(Error::Corrupt);
    }
    let size = 1u64 << tl;
    let mut p = 2;
    let mut sum = 0u64;
    norm.clear();
    for _ in 0..=src[1] as usize {
        let (v, k) = varint::get(&src[p..]).ok_or(Error::Corrupt)?;
        if v > size {
            return Err(Error::Corrupt);
        }
        p += k;
        norm.push(v as u16);
        sum += v;
    }
    if sum != size {
        return Err(Error::Corrupt);
    }
    Ok((tl, p))
}

/// Builds a decoding table from `norm`, calling `f(state, sym, nb_bits,
/// new_state)` for each state.
#[inline]
pub(crate) fn build_dec(
    norm: &[u16],
    tl: u32,
    spread_buf: &mut Vec<u8>,
    mut f: impl FnMut(usize, u8, u8, u16),
) {
    let size = 1usize << tl;
    spread(norm, tl, spread_buf);
    let mut next = [0u32; 256];
    for (s, &c) in norm.iter().enumerate() {
        next[s] = c as u32;
    }
    for (u, &s) in spread_buf.iter().enumerate().take(size) {
        let x = next[s as usize];
        next[s as usize] += 1;
        let nb = tl - (31 - x.leading_zeros());
        f(u, s, nb as u8, ((x << nb) - size as u32) as u16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    /// Codes symbols with one table and two states, then decodes them.
    #[test]
    fn tables_round_trip() {
        let mut r = Rng::new(1);
        for n in [1usize, 2, 10, 1000, 50_000] {
            for alpha in [1u32, 2, 5, 40] {
                let syms: Vec<u8> = (0..n)
                    .map(|_| (r.exp() * alpha as f64 / 3.0).min(alpha as f64 - 1.0) as u8)
                    .collect();
                let mut counts = [0u32; 256];
                syms.iter().for_each(|&s| counts[s as usize] += 1);
                let mut t = EncTable::default();
                t.build(&counts, n, 9);
                let mut hdr = Vec::new();
                t.write_header(&mut hdr);
                let mut stream = Vec::new();
                {
                    let mut w = BitWriter::new(&mut stream);
                    let mut st = t.start();
                    for &s in syms.iter().rev() {
                        t.put(&mut st, s, &mut w);
                    }
                    t.finish(st, &mut w);
                    w.close();
                }
                let mut norm = Vec::new();
                let (tl, used) = read_header(&hdr, 9, &mut norm).unwrap();
                assert_eq!(used, hdr.len());
                let mut table = vec![(0u8, 0u8, 0u16); 1 << tl];
                let mut sp = Vec::new();
                build_dec(&norm, tl, &mut sp, |u, s, nb, ns| table[u] = (s, nb, ns));
                let mut short = [0u8; 8];
                let mut rd = BackBits::new(&stream, &mut short).unwrap();
                let mut st = rd.read(tl) as usize;
                for &want in &syms {
                    rd.refill();
                    let (s, nb, ns) = table[st];
                    assert_eq!(s, want);
                    st = ns as usize + rd.read(nb as u32) as usize;
                }
                assert_eq!((rd.remaining(), st), (0, 0));
            }
        }
    }
}
