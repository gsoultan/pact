//! Table-based asymmetric numeral system coder (tANS), the entropy stage of
//! pact's LZ engine.
//!
//! A section codes symbols below 256 with a table of `1 << table_log` states.
//! Its header is the normalised count of each symbol; both ends build the same
//! tables from it. Two states alternate between symbols so the decoder can
//! overlap table lookups.

use crate::Error;
use crate::bitio::BitWriter;
use crate::varint;

pub const MIN_TABLE_LOG: u32 = 5;
#[cfg(test)]
pub const MAX_TABLE_LOG: u32 = 12;

pub const MODE_RAW: u8 = 0;
pub const MODE_RLE: u8 = 1;
pub const MODE_TANS: u8 = 2;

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

/// Encodes sections. Reuse one to keep its tables.
pub struct Encoder {
    state_table: Vec<u16>,
    sym_tt: [EncSym; 256],
    counts: [u32; 256],
    norm: Vec<u16>,
    spread: Vec<u8>,
    cumul: Vec<usize>,
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder {
            state_table: Vec::new(),
            sym_tt: [EncSym::default(); 256],
            counts: [0; 256],
            norm: Vec::new(),
            spread: Vec::new(),
            cumul: Vec::new(),
        }
    }
}

impl Encoder {
    fn build(&mut self, table_log: u32) {
        let size = 1usize << table_log;
        spread(&self.norm, table_log, &mut self.spread);
        self.cumul.clear();
        self.cumul.push(0);
        for (s, &n) in self.norm.iter().enumerate() {
            let c = self.cumul[s] + n as usize;
            self.cumul.push(c);
        }
        self.state_table.clear();
        self.state_table.resize(size, 0);
        let mut next: [usize; 256] = [0; 256];
        next[..self.norm.len()].copy_from_slice(&self.cumul[..self.norm.len()]);
        for u in 0..size {
            let s = self.spread[u] as usize;
            self.state_table[next[s]] = (size + u) as u16;
            next[s] += 1;
        }
        for (s, &n) in self.norm.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let n = n as u32;
            let max_bits_out = if n > 1 {
                table_log - (31 - (n - 1).leading_zeros())
            } else {
                table_log
            };
            let min_state_plus = n << max_bits_out;
            self.sym_tt[s] = EncSym {
                delta_nb_bits: (max_bits_out << 16).wrapping_sub(min_state_plus),
                delta_find_state: self.cumul[s] as i32 - n as i32,
            };
        }
    }

    /// Appends a section for `syms` to `dst`: a mode byte, then for tANS the
    /// header and the backward bit stream with its length.
    pub fn encode(&mut self, dst: &mut Vec<u8>, syms: &[u8], max_log: u32) {
        if syms.is_empty() {
            dst.push(MODE_RAW);
            return;
        }
        self.counts = [0; 256];
        let mut max_sym = 0usize;
        for &s in syms {
            self.counts[s as usize] += 1;
        }
        let mut distinct = 0;
        for (s, &c) in self.counts.iter().enumerate() {
            if c > 0 {
                distinct += 1;
                max_sym = s;
            }
        }
        if distinct == 1 {
            dst.push(MODE_RLE);
            dst.push(syms[0]);
            return;
        }
        if syms.len() < 32 {
            dst.push(MODE_RAW);
            dst.extend_from_slice(syms);
            return;
        }
        let table_log = choose_table_log(syms.len(), max_log);
        let mut norm = std::mem::take(&mut self.norm);
        normalize(
            &self.counts[..=max_sym],
            syms.len() as u32,
            table_log,
            &mut norm,
        );
        self.norm = norm;
        self.build(table_log);

        let start = dst.len();
        dst.push(MODE_TANS);
        dst.push(table_log as u8);
        dst.push(max_sym as u8);
        for &n in &self.norm {
            varint::put(dst, n as u64);
        }
        let len_at = dst.len();
        dst.extend_from_slice(&[0; 4]);

        let size = 1u32 << table_log;
        let mut st = [size, size];
        {
            let mut w = BitWriter::new(dst);
            for i in (0..syms.len()).rev() {
                let tt = self.sym_tt[syms[i] as usize];
                let state = st[i & 1];
                let nb = state.wrapping_add(tt.delta_nb_bits) >> 16;
                w.write(state as u64, nb);
                st[i & 1] =
                    self.state_table[((state >> nb) as i32 + tt.delta_find_state) as usize] as u32;
            }
            w.write((st[1] - size) as u64, table_log);
            w.write((st[0] - size) as u64, table_log);
            w.close_backward();
        }
        let slen = (dst.len() - len_at - 4) as u32;
        dst[len_at..len_at + 4].copy_from_slice(&slen.to_le_bytes());

        // Fall back to raw if coding did not pay.
        if dst.len() - start > syms.len() {
            dst.truncate(start);
            dst.push(MODE_RAW);
            dst.extend_from_slice(syms);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct DecEntry {
    new_state: u16,
    sym: u8,
    nb_bits: u8,
}

/// Decodes sections. Reuse one to keep its buffers.
#[derive(Default)]
pub struct Decoder {
    table: Vec<DecEntry>,
    norm: Vec<u16>,
    spread: Vec<u8>,
    pad: Vec<u8>,
}

impl Decoder {
    /// Reads a section holding exactly `out.len()` symbols into `out`, and
    /// returns the number of bytes of `src` it used.
    pub fn decode(&mut self, out: &mut [u8], src: &[u8], max_log: u32) -> Result<usize, Error> {
        let n = out.len();
        let mode = *src.first().ok_or(Error::Corrupt)?;
        match mode {
            MODE_RAW => {
                if src.len() < 1 + n {
                    return Err(Error::Corrupt);
                }
                out.copy_from_slice(&src[1..1 + n]);
                return Ok(1 + n);
            }
            MODE_RLE => {
                let s = *src.get(1).ok_or(Error::Corrupt)?;
                out.fill(s);
                return Ok(2);
            }
            MODE_TANS => {}
            _ => return Err(Error::Corrupt),
        }
        if src.len() < 3 {
            return Err(Error::Corrupt);
        }
        let table_log = src[1] as u32;
        let max_sym = src[2] as usize;
        if !(MIN_TABLE_LOG..=max_log).contains(&table_log) {
            return Err(Error::Corrupt);
        }
        let size = 1usize << table_log;
        let mut p = 3;
        self.norm.clear();
        let mut sum = 0usize;
        for _ in 0..=max_sym {
            let (v, k) = varint::get(&src[p..]).ok_or(Error::Corrupt)?;
            if v > size as u64 {
                return Err(Error::Corrupt);
            }
            p += k;
            self.norm.push(v as u16);
            sum += v as usize;
        }
        if sum != size || src.len() < p + 4 {
            return Err(Error::Corrupt);
        }
        let slen = u32::from_le_bytes(src[p..p + 4].try_into().unwrap()) as usize;
        p += 4;
        if slen > src.len() - p {
            return Err(Error::Corrupt);
        }
        let stream = &src[p..p + slen];
        p += slen;

        // Build the decoding table.
        spread(&self.norm, table_log, &mut self.spread);
        self.table.clear();
        self.table.resize(size, DecEntry::default());
        let mut next: [u32; 256] = [0; 256];
        for (s, &c) in self.norm.iter().enumerate() {
            next[s] = c as u32;
        }
        for u in 0..size {
            let s = self.spread[u];
            let x = next[s as usize];
            next[s as usize] += 1;
            let nb = table_log - (31 - x.leading_zeros());
            self.table[u] = DecEntry {
                sym: s,
                nb_bits: nb as u8,
                new_state: ((x << nb) - size as u32) as u16,
            };
        }

        // Read the stream backward through a 64-bit window. The padded copy
        // puts 8 zero bytes in front, so a window never starts before 0.
        let last = *stream.last().ok_or(Error::Corrupt)?;
        if last == 0 {
            return Err(Error::Corrupt);
        }
        self.pad.clear();
        self.pad.extend_from_slice(&[0; 8]);
        self.pad.extend_from_slice(stream);
        self.pad.extend_from_slice(&[0; 8]);
        let mut r = BackBits::new(
            &self.pad,
            64 + (stream.len() - 1) * 8 + (7 - last.leading_zeros() as usize),
        );
        let tl = table_log;
        if r.remaining() < 2 * tl as usize {
            return Err(Error::Corrupt);
        }
        let mask = (size - 1) as u32;
        let mut s0 = r.read(tl) as u32;
        let mut s1 = r.read(tl) as u32;
        let tbl = &self.table[..size];

        let mut i = 0;
        // Fast loop: four symbols per refill while enough bits remain.
        while i + 4 <= n && r.remaining() >= 4 * tl as usize {
            r.refill();
            let e0 = tbl[(s0 & mask) as usize];
            let e1 = tbl[(s1 & mask) as usize];
            out[i] = e0.sym;
            out[i + 1] = e1.sym;
            s0 = e0.new_state as u32 + r.read(e0.nb_bits as u32) as u32;
            s1 = e1.new_state as u32 + r.read(e1.nb_bits as u32) as u32;
            let e0 = tbl[(s0 & mask) as usize];
            let e1 = tbl[(s1 & mask) as usize];
            out[i + 2] = e0.sym;
            out[i + 3] = e1.sym;
            s0 = e0.new_state as u32 + r.read(e0.nb_bits as u32) as u32;
            s1 = e1.new_state as u32 + r.read(e1.nb_bits as u32) as u32;
            i += 4;
        }
        while i < n {
            r.refill();
            let st = if i & 1 == 0 { &mut s0 } else { &mut s1 };
            let e = tbl[(*st & mask) as usize];
            out[i] = e.sym;
            if (e.nb_bits as usize) > r.remaining() {
                return Err(Error::Corrupt);
            }
            *st = e.new_state as u32 + r.read(e.nb_bits as u32) as u32;
            i += 1;
        }
        if r.remaining() != 0 || s0 != 0 || s1 != 0 {
            return Err(Error::Corrupt);
        }
        Ok(p)
    }
}

/// Reads a backward stream through a 64-bit window. `buf` starts with 8
/// zero bytes of padding; data bits run from bit 64 to `end`.
struct BackBits<'a> {
    buf: &'a [u8],
    word: u64,
    at: usize,     // byte index of the window
    consumed: u32, // bits taken from the top of the window
}

impl<'a> BackBits<'a> {
    fn new(buf: &'a [u8], end: usize) -> Self {
        // Window covers bits [at*8, at*8+64); its top 64-consumed bits are left.
        let at = (end.saturating_sub(57)) >> 3;
        let consumed = (at * 8 + 64 - end) as u32;
        let mut r = BackBits {
            buf,
            word: 0,
            at,
            consumed,
        };
        r.word = r.load();
        r
    }

    #[inline(always)]
    fn load(&self) -> u64 {
        u64::from_le_bytes(self.buf[self.at..self.at + 8].try_into().unwrap())
    }

    /// Bits left before the start of the data.
    #[inline(always)]
    fn remaining(&self) -> usize {
        (self.at * 8 + 64 - self.consumed as usize).saturating_sub(64)
    }

    /// Moves the window down so at least 57 bits are unread, as far as the
    /// start allows.
    #[inline(always)]
    fn refill(&mut self) {
        let back = (self.consumed >> 3) as usize;
        let back = back.min(self.at);
        self.at -= back;
        self.consumed -= (back * 8) as u32;
        self.word = self.load();
    }

    /// Takes `n` bits (n <= 32, at most 57 since the last refill).
    #[inline(always)]
    fn read(&mut self, n: u32) -> u64 {
        let v = ((self.word << (self.consumed & 63)) >> 1) >> (63 - n);
        self.consumed += n;
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    fn round_trip(syms: &[u8]) -> usize {
        let mut e = Encoder::default();
        let mut enc = Vec::new();
        e.encode(&mut enc, syms, MAX_TABLE_LOG);
        let mut d = Decoder::default();
        let mut out = vec![0; syms.len()];
        let used = d.decode(&mut out, &enc, MAX_TABLE_LOG).expect("decode");
        assert_eq!(used, enc.len());
        assert_eq!(out, syms);
        enc.len()
    }

    #[test]
    fn round_trips() {
        let mut r = Rng::new(1);
        for n in [0usize, 1, 2, 31, 32, 33, 100, 1000, 4096, 100_000] {
            for alpha in [1u32, 2, 3, 16, 64, 256] {
                let syms: Vec<u8> = (0..n)
                    .map(|_| (r.exp() * alpha as f64 / 4.0).min(alpha as f64 - 1.0) as u8)
                    .collect();
                round_trip(&syms);
            }
        }
    }

    #[test]
    fn near_entropy() {
        let mut r = Rng::new(3);
        let syms: Vec<u8> = (0..100_000)
            .map(|_| {
                if r.below(10) == 0 {
                    r.below(4) as u8 + 1
                } else {
                    0
                }
            })
            .collect();
        // Entropy is about 0.669 bits a symbol: 8363 bytes.
        assert!(round_trip(&syms) <= 8363 * 103 / 100);
    }

    #[test]
    fn garbage_never_panics() {
        let mut r = Rng::new(9);
        let mut e = Encoder::default();
        let mut seed = Vec::new();
        e.encode(
            &mut seed,
            &b"hello hello hello hello hello hello hello".repeat(3),
            MAX_TABLE_LOG,
        );
        let mut d = Decoder::default();
        for _ in 0..200_000 {
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                let at = r.below(src.len() as u32) as usize;
                src[at] = r.next() as u8;
            }
            let mut out = vec![0; r.below(200) as usize];
            let _ = d.decode(&mut out, &src, MAX_TABLE_LOG);
        }
    }
}
