#![no_main]
use libfuzzer_sys::fuzz_target;

// Lines that are split into columns come back at any level, whatever they say. Damage to
// what is between must not panic.
fuzz_target!(|data: &[u8]| {
    let Some((&[how, lo, hi, flip, times], src)) = data.split_first_chunk() else { return };
    let opt = pressa::Options {
        level: 1 + how as u32 % pressa::MAX_LEVEL,
        block_log: 18,
        threads: 1,
        checksum: false,
        logs: true,
        ..Default::default()
    };
    // Splitting has to pay, so what the fuzzer makes up is among plain lines, and comes
    // again with other digits.
    let mut log = Vec::new();
    for i in 0..1 + times as usize {
        log.extend(src.iter().map(|&b| match b {
            b'0'..=b'9' => b'0' + (b - b'0' + (i * i) as u8 % 7) % 10,
            _ => b,
        }));
        log.extend(format!("\n{} request {} took {}ms\n", 1_000_000 + 37 * i, i, i * i % 91).bytes());
    }
    let mut enc = pressa::compress(&log, &opt);
    assert!(pressa::decompress(&enc, &opt).unwrap() == log);
    let small = pressa::Options { max_output: 1 << 22, ..opt };
    for at in [u16::from_le_bytes([lo, hi]) as usize, lo as usize] {
        let at = at % enc.len();
        enc[at] ^= flip;
        let _ = pressa::decompress(&enc, &small);
    }
});
