#![no_main]
use libfuzzer_sys::fuzz_target;
use std::io::{Read, Write};

// Messages that refer to those before them come back as they were, at any level.
// Damage to what is between must not panic.
fuzz_target!(|data: &[u8]| {
    let Some((&[how, lo, hi, flip], src)) = data.split_first_chunk() else { return };
    let level = 1 + how as u32 % pressa::MAX_LEVEL;
    // Enough to go round the history a few times now and then.
    let times = match how as usize / pressa::MAX_LEVEL as usize {
        25 => 1 + 300_000 / (src.len() + 1).max(300),
        n => 1 + n,
    };
    let mut e = pressa::stream::Encoder::new(Vec::new(), level).history(16);
    let mut all = Vec::new();
    for i in 0..times {
        // The same with a few changes, and cut in another way.
        let from = all.len();
        all.extend_from_slice(src);
        for k in (i..src.len()).step_by(97) {
            all[from + k] = all[from + k].wrapping_add(i as u8);
        }
        for m in all[from..].chunks(1 + (lo as usize * 16 + i * 7)) {
            e.write_all(m).unwrap();
            e.flush().unwrap();
        }
    }
    let mut enc = e.finish().unwrap();
    let mut out = Vec::new();
    pressa::stream::Decoder::new(&enc[..]).read_to_end(&mut out).unwrap();
    assert!(out == all);
    let at = u16::from_le_bytes([lo, hi]) as usize % enc.len();
    enc[at] ^= flip;
    let _ = pressa::stream::Decoder::new(&enc[..]).max_block_log(20).read_to_end(&mut out);
});
