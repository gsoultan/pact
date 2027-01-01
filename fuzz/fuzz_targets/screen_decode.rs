#![no_main]

// Any bytes, as a stream of packets, must decode or be refused: never a
// panic, a hang or an allocation beyond the limits.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut dec = pressa_screen::Decoder::new();
    // The first two bytes say where to cut the input into two packets.
    if data.len() < 2 {
        return;
    }
    let cut = (u16::from_le_bytes([data[0], data[1]]) as usize).min(data.len() - 2);
    let (a, b) = data[2..].split_at(cut);
    let _ = dec.decode(a);
    let _ = dec.decode(b);
});
