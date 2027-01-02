#![no_main]
use libfuzzer_sys::fuzz_target;

// Any bytes, at any level, come back as they were. Damage to what is between
// must not panic.
fuzz_target!(|data: &[u8]| {
    let Some((&[how, lo, hi, flip], src)) = data.split_first_chunk() else { return };
    let opt = pressa::Options {
        level: 1 + how as u32 % pressa::MAX_LEVEL,
        // The dictionary is for blocks of up to 1 << 16.
        block_log: 16 + lo as u32 % 2,
        threads: 1,
        checksum: false,
        ..Default::default()
    };
    // Level 9 has a coder of its own only for blocks longer than most inputs
    // here, so these repeat, with a few changes.
    let mut src = src.repeat(1 + how as usize / pressa::MAX_LEVEL as usize);
    for i in (0..src.len()).step_by(997) {
        src[i] = src[i].wrapping_add((i >> 10) as u8);
    }
    let mut enc = pressa::compress(&src, &opt);
    assert_eq!(pressa::decompress(&enc, &opt).unwrap(), src);
    let at = u16::from_le_bytes([lo, hi]) as usize % enc.len();
    enc[at] ^= flip;
    let _ = pressa::decompress(&enc, &pressa::Options { max_output: 1 << 22, ..opt });
});
