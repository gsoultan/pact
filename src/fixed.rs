//! Huffman codes that both sides know, for sections too short to pay for a code
//! of their own. They were fitted to pieces of 150 to 4000 bytes of JSON,
//! source code, logs and other text, none of it from the sets that the
//! benchmarks use.

use crate::huff::{LUT_SIZE, MAX_LEN};

/// A code, with the tables that the encoder and the decoder of `huff` use.
pub(crate) struct Fixed {
    pub(crate) lens: [u8; 256],
    /// See `huff::Encoder::codes`.
    pub(crate) codes: [u64; 256],
    /// See `huff::Decoder::x1`.
    pub(crate) x1: [u16; LUT_SIZE],
}

/// The codes for literals, commands, length bytes and offset symbols: the
/// length of each symbol's, a hexadecimal digit each.
const LENS: [[&[u8; 64]; 4]; 4] = [
    // Literals.
    [
        b"bbbbbbbbb96bbbbbbbbbbbbbbbbbbbbb4a69aba9888a7666666778788869989b",
        b"98989899a8bb99889b8889a9bab9a9a795655466658856556a5546787798a8bb",
        b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbabaabbbbbbbbbbbbbbbbbbbbbb",
    ],
    // Commands.
    [
        b"bbbbb8a7b8a7b8a8b8b8b9b9bab9bababababababbbabbbbbabbbbb9bbbbb797",
        b"bbbb9bbbabb9abbabbbbbbbbabbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb8bbb",
        b"bbbbbbbbbbb9bbbabbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb9bbb",
        b"bbbbbbbb577357846784588568956895689679a679a68aa78ab78aa78aa74774",
    ],
    // Length bytes.
    [
        b"34444555555566666677777777787788788788888889988899999988999a99a8",
        b"9aa99aaababb9a8bbaa9aaabaabbbbbbbbabbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb9bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ],
    // Offset symbols.
    [
        b"9aab9a9877676666555666665555555556656666666666667777777789988988",
        b"bbbbbabbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ],
];

pub(crate) static FIXED: [Fixed; 4] = [
    Fixed::new(&LENS[0]),
    Fixed::new(&LENS[1]),
    Fixed::new(&LENS[2]),
    Fixed::new(&LENS[3]),
];

impl Fixed {
    const fn new(digits: &[&[u8; 64]; 4]) -> Self {
        let mut f = Fixed {
            lens: [0; 256],
            codes: [0; 256],
            x1: [0; LUT_SIZE],
        };
        let mut s = 0;
        while s < 256 {
            let d = digits[s / 64][s % 64];
            f.lens[s] = if d >= b'a' { d - b'a' + 10 } else { d - b'0' };
            s += 1;
        }
        // Longer codes take the lower values, ties go by symbol.
        let (mut l, mut at) = (MAX_LEN as usize, 0);
        while l > 0 {
            let mut s = 0;
            while s < 256 {
                if f.lens[s] as usize == l {
                    f.codes[s] = (at as u64) << (64 - MAX_LEN) | l as u64;
                    let end = at + (1 << (MAX_LEN as usize - l));
                    while at < end {
                        f.x1[at] = (s << 8 | l) as u16;
                        at += 1;
                    }
                }
                s += 1;
            }
            l -= 1;
        }
        assert!(at == LUT_SIZE);
        f
    }
}
