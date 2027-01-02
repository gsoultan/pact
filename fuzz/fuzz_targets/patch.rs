#![no_main]
use libfuzzer_sys::fuzz_target;
use pressa::patch::{Decoder, Encoder, apply};

// A new version comes back from the old one, at any level. Damage to the patch, and
// another old version, must not panic.
fuzz_target!(|data: &[u8]| {
    let Some((&[how, lo, hi, flip, cut], src)) = data.split_first_chunk() else { return };
    let level = 1 + how as u32 % pressa::MAX_LEVEL;
    let (old, rest) = src.split_at(src.len() * cut as usize / 255);
    // Longer versions, so that there are copies, with the changes the fuzzer made.
    let times = 1 + how as usize / pressa::MAX_LEVEL as usize;
    let old: Vec<u8> = (0..times).flat_map(|i| old.iter().map(move |b| b ^ i as u8)).collect();
    let mut new = old.clone();
    for (i, edit) in rest.chunks(9).enumerate() {
        let (to, with) = edit.split_at(edit.len().min(3));
        let at = to.iter().fold(i, |n, &b| n * 256 + b as usize) % (new.len() + 1);
        let end = (at + i % 40).min(new.len());
        new.splice(at..end, with.iter().copied());
    }
    let mut patch = Vec::new();
    Encoder::new(level).encode_into(&old, &new, &mut patch);
    assert!(apply(&old, &patch).unwrap() == new);
    let mut other = old.clone();
    if let Some(b) = other.get_mut(lo as usize) {
        *b ^= flip;
    }
    let _ = apply(&other, &patch);
    let at = u16::from_le_bytes([lo, hi]) as usize % patch.len();
    patch[at] ^= flip;
    let mut out = Vec::new();
    let _ = Decoder::new().decode_into(&old, &patch, &mut out, 1 << 20);
    // What the fuzzer makes up as a whole.
    let _ = Decoder::new().decode_into(&old, rest, &mut out, 1 << 20);
});
