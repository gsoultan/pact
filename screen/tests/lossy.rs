//! Picture tiles: lossy where it is a photo, exact everywhere else, and exact
//! everywhere once the picture holds still.

use pressa_screen::{Decoder, Encoder, EncoderConfig, Frame, PixelFormat, max_packet_len};

/// A photo on the right half (smooth, many colours), text-like marks on
/// white on the left.
fn screen(w: usize, h: usize, t: usize) -> Vec<u8> {
    let mut px = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            let v: [u8; 3] = if x >= w / 2 {
                let (fx, fy) = (x as f32 + t as f32 * 3.0, y as f32);
                let a = (fx * 0.05).sin() * (fy * 0.07).cos();
                let b = ((fx + fy) * 0.021).sin();
                let n = ((x * 7919 + y * 104729 + t * 31) % 17) as f32;
                [
                    (128.0 + 90.0 * a + n) as u8,
                    (120.0 + 70.0 * b + n) as u8,
                    (100.0 + 60.0 * a * b + n) as u8,
                ]
            } else if (x / 3 + y / 5 + t) % 7 == 0 && y % 12 < 9 {
                [20, 20, 30]
            } else {
                [255, 255, 255]
            };
            px[o..o + 4].copy_from_slice(&[v[2], v[1], v[0], 0]);
        }
    }
    px
}

fn psnr(src: &[u8], rgba: &[u8], w: usize, x0: usize, x1: usize) -> f64 {
    let (mut se, mut n) = (0f64, 0f64);
    for (i, (s, d)) in src.chunks_exact(4).zip(rgba.chunks_exact(4)).enumerate() {
        let x = i % w;
        if x < x0 || x >= x1 {
            continue;
        }
        for (a, b) in [(s[2], d[0]), (s[1], d[1]), (s[0], d[2])] {
            se += (a as f64 - b as f64).powi(2);
            n += 1.0;
        }
    }
    if se == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 * n / se).log10()
    }
}

fn exact(src: &[u8], rgba: &[u8], w: usize, x0: usize, x1: usize) -> bool {
    psnr(src, rgba, w, x0, x1).is_infinite()
}

#[test]
fn pictures_are_lossy_text_is_exact_and_settles_exact() {
    for fast in [false, true] {
        pictures(fast);
    }
}

fn pictures(fast: bool) {
    let (w, h) = (512, 256);
    let mut enc = Encoder::new(EncoderConfig {
        fast,
        picture_quality: 70,
        sharpen_after: 2,
        ..EncoderConfig::default()
    });
    let mut dec = Decoder::new();
    let mut out = Vec::with_capacity(max_packet_len(w as u32, h as u32));
    let cap = out.capacity();
    let mut lossy_seen = false;
    let mut last = Vec::new();
    for t in 0..5 {
        let f = screen(w, h, t);
        let st = enc
            .encode(
                &Frame::new(&f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
                &mut out,
            )
            .unwrap();
        assert_eq!(out.capacity(), cap, "the packet buffer grew");
        lossy_seen |= st.picture > 0;
        dec.decode(&out).unwrap();
        // Text tiles never lose a pixel.
        assert!(
            exact(&f, dec.pixels(), w, 0, w / 2 - 64),
            "text changed at frame {t}"
        );
        let q = psnr(&f, dec.pixels(), w, w / 2, w);
        assert!(q > 30.0, "picture at {q:.1} dB in frame {t}");
        last = f;
    }
    assert!(lossy_seen, "no tile was coded as a picture");
    // The picture holds still: it is sharpened to exact.
    for _ in 0..4 {
        enc.encode(
            &Frame::new(&last, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
            &mut out,
        )
        .unwrap();
        dec.decode(&out).unwrap();
    }
    assert!(
        exact(&last, dec.pixels(), w, 0, w),
        "the settled screen is not exact"
    );
}

#[test]
fn sliding_content_is_found_and_exact() {
    // A pattern that slides sideways a few pixels a frame, like a live chart.
    let (w, h) = (320, 192);
    let frame = |t: usize| -> Vec<u8> {
        let mut px = vec![255u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let u = x + t * 5;
                let c = (u * 37 % 251) as u8;
                if (u / 4 + y / 9) % 5 == 0
                    || (y as f32 - 96.0 - 50.0 * (u as f32 / 23.0).sin()).abs() < 2.0
                {
                    let o = (y * w + x) * 4;
                    px[o..o + 4].copy_from_slice(&[c, 40, 255 - c, 0]);
                }
            }
        }
        px
    };
    let mut enc = Encoder::new(EncoderConfig::default());
    let mut dec = Decoder::new();
    let mut out = Vec::new();
    let mut moved = 0;
    for t in 0..6 {
        let f = frame(t);
        let st = enc
            .encode(
                &Frame::new(&f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
                &mut out,
            )
            .unwrap();
        moved += st.moved;
        dec.decode(&out).unwrap();
        assert!(exact(&f, dec.pixels(), w, 0, w), "frame {t} not exact");
    }
    assert!(moved > 0, "no motion found");
}

#[test]
fn damaged_lossy_packets_do_not_panic() {
    let (w, h) = (256, 128);
    let mut enc = Encoder::new(EncoderConfig {
        picture_quality: 60,
        sharpen_after: 1,
        ..EncoderConfig::default()
    });
    let mut packets = Vec::new();
    for t in 0..4 {
        let f = screen(w, h, t);
        let mut out = Vec::new();
        enc.encode(
            &Frame::new(&f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
            &mut out,
        )
        .unwrap();
        packets.push(out);
    }
    let mut seed = 1u64;
    for round in 0..300 {
        let mut dec = Decoder::new();
        for (k, p) in packets.iter().enumerate() {
            let mut p = p.clone();
            if k == round % packets.len() {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let i = (seed >> 33) as usize % p.len();
                p[i] ^= 1 << ((seed >> 20) % 8);
                if round % 3 == 0 {
                    p.truncate(i);
                }
            }
            let _ = dec.decode(&p);
        }
    }
}
