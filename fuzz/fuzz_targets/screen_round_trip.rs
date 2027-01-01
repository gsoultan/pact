#![no_main]

// Any small screen, any few frames: what comes out is what went in, and with
// lossy pictures on, it is exact once the screen holds still.
use libfuzzer_sys::fuzz_target;
use pressa_screen::{Decoder, Encoder, EncoderConfig, Frame, PixelFormat};

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        return;
    }
    let w = 1 + data[0] as usize % 150;
    let h = 1 + data[1] as usize % 150;
    let cache = [0, 1, 16, 2048][data[2] as usize % 4];
    let px = &data[4..];
    if px.is_empty() {
        return;
    }
    let frame = |k: usize| -> Vec<u8> { (0..w * h * 4).map(|i| px[(i + k * 7) % px.len()]).collect() };
    let lossy = data[3] & 2 == 2;
    let mut enc = Encoder::new(EncoderConfig {
        cache_tiles: cache,
        scroll: data[3] & 1 == 1,
        picture_quality: if lossy { 20 + data[3] as u8 % 80 } else { 0 },
        sharpen_after: 1,
        fast: data[3] & 4 == 4,
    });
    let mut dec = Decoder::new();
    let mut out = Vec::new();
    for k in 0..5 {
        // With lossy pictures the last frames repeat, so they must come out exact.
        let f = frame(if lossy { k.min(2) } else { k });
        enc.encode(&Frame::new(&f, w as u32, h as u32, w * 4, PixelFormat::Bgrx), &mut out).unwrap();
        dec.decode(&out).unwrap();
        if lossy && k < 4 {
            continue;
        }
        for (s, d) in f.chunks_exact(4).zip(dec.pixels().chunks_exact(4)) {
            assert_eq!([s[2], s[1], s[0], 255], [d[0], d[1], d[2], d[3]]);
        }
    }
});
