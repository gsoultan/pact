//! Round trips of data mixed from pieces of many kinds. What one chunk of a
//! block leaves behind matters to the next, so chunks have to be unlike their
//! neighbours: all noise, all one match, easy to predict.
//!
//! Chunks are large, so this tries few. With `RUSTFLAGS="--cfg fuzzing"` they
//! are small, and it tries many more.

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ z >> 31
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Appends `n` bytes of some kind and returns which.
fn piece(r: &mut Rng, v: &mut Vec<u8>, n: usize) -> &'static str {
    let end = v.len() + n;
    let kind = match r.below(8) {
        0 | 1 => {
            v.extend((0..n).map(|_| r.next() as u8));
            "noise"
        }
        2 => {
            v.resize(end, r.below(2) as u8);
            "run"
        }
        3 if !v.is_empty() => {
            let back = 1 + r.below(v.len());
            (0..n).for_each(|_| v.push(v[v.len() - back]));
            "copy"
        }
        4 if !v.is_empty() => {
            let (back, one_in) = (1 + r.below(v.len()), 2 + r.below(200));
            for _ in 0..n {
                v.push(match r.below(one_in) {
                    0 => r.next() as u8,
                    _ => v[v.len() - back],
                });
            }
            "changed copy"
        }
        5 => {
            while v.len() < end {
                let digit = r.below(10) as u8;
                v.extend([b'0' + digit, b'a' + 2 * digit + r.below(3) as u8]);
            }
            "digits"
        }
        6 => {
            let (len, mut count) = (4 + r.below(30), r.next() as u32);
            let record: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
            while v.len() < end {
                count = count.wrapping_add(7 + r.below(3) as u32);
                v.extend(count.to_le_bytes());
                v.extend(&record[4..]);
            }
            "records"
        }
        _ => {
            let words = [
                "alpha ", "beta ", "gamma", "the ", "of ", "ing ", "\n", "{\"", "\"}",
            ];
            while v.len() < end {
                v.extend(words[r.below(words.len())].bytes());
            }
            "words"
        }
    };
    v.truncate(end);
    kind
}

#[test]
fn mixed_pieces_come_back() {
    // The raw length of most chunks, and how many blocks to try per level.
    let (chunk, rounds) = if cfg!(fuzzing) {
        (1 << 12, 1000)
    } else {
        (1 << 18, 4)
    };
    for level in 1..=pressa::MAX_LEVEL {
        for case in 0..rounds {
            let mut r = Rng(case << 8 | level as u64);
            let (mut src, mut what) = (Vec::new(), String::new());
            // Short blocks come after the dictionary, so some are longer.
            let more = if cfg!(fuzzing) && case % 4 == 3 {
                30
            } else {
                0
            };
            for _ in 0..more + 2 + r.below(5) {
                let n = match r.below(4) {
                    0 => 1 + r.below(100),
                    1 => 1 + r.below(chunk),
                    // Up to about where a chunk ends, or the one after.
                    _ => {
                        let left = (1 + r.below(2)) * chunk - src.len() % chunk;
                        (left + 20).saturating_sub(r.below(40)).max(1)
                    }
                };
                what += &format!("{n} {}, ", piece(&mut r, &mut src, n));
            }
            let opt = pressa::Options {
                level,
                threads: 1,
                ..Default::default()
            };
            let enc = pressa::compress(&src, &opt);
            let dec = pressa::decompress(&enc, &opt);
            assert!(
                dec.as_ref() == Ok(&src),
                "level {level}, case {case}: {what}"
            );
        }
    }
}
