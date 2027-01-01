use pressa_screen::{
    Decoder, Encoder, EncoderConfig, Error, Frame, PixelFormat, Rect, max_packet_len,
};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

/// A screen-like picture: a background, boxes, "text" of a few colours, and
/// a noisy patch.
fn draw(w: usize, h: usize, seed: u64, shift: usize) -> Vec<u8> {
    let mut r = Rng(seed);
    let mut px = vec![0u8; w * h * 4];
    for (i, p) in px.chunks_exact_mut(4).enumerate() {
        let (x, y) = (i % w, i / w + shift);
        let v: [u8; 3] = if (x / 7 + y / 11) % 5 == 0 && (x * 31 + y * 17) % 13 < 6 {
            [20, 20, 30]
        } else if x > w / 2 && y % 97 < 40 {
            [(x * 3) as u8, (y * 2) as u8, 128]
        } else {
            [240, 240, 236]
        };
        p.copy_from_slice(&[v[2], v[1], v[0], 0xAB]);
    }
    for _ in 0..(w * h / 50) {
        let i = (r.next() as usize % (w * h)) * 4;
        if (i / 4) % w < w / 4 {
            px[i] = r.next() as u8;
            px[i + 1] = r.next() as u8;
        }
    }
    px
}

fn rgb_eq(src: &[u8], w: usize, h: usize, stride: usize, fmt: PixelFormat, rgba: &[u8]) {
    for y in 0..h {
        for x in 0..w {
            let s = &src[y * stride + x * 4..];
            let d = &rgba[(y * w + x) * 4..];
            let want = match fmt {
                PixelFormat::Bgrx => [s[2], s[1], s[0], 255],
                PixelFormat::Rgbx => [s[0], s[1], s[2], 255],
            };
            assert_eq!(&d[..4], &want, "pixel ({x}, {y})");
        }
    }
}

fn check_stream(frames: &[Vec<u8>], w: usize, h: usize, cfg: EncoderConfig) -> usize {
    let mut enc = Encoder::new(cfg);
    let mut dec = Decoder::new();
    let mut out = Vec::with_capacity(max_packet_len(w as u32, h as u32));
    let cap = out.capacity();
    let mut total = 0;
    for f in frames {
        let frame = Frame::new(f, w as u32, h as u32, w * 4, PixelFormat::Bgrx);
        enc.encode(&frame, &mut out).unwrap();
        assert_eq!(out.capacity(), cap, "the packet buffer grew");
        total += out.len();
        dec.decode(&out).unwrap();
        rgb_eq(f, w, h, w * 4, PixelFormat::Bgrx, dec.pixels());
    }
    total
}

#[test]
fn sizes() {
    for (w, h) in [
        (1, 1),
        (1, 200),
        (200, 1),
        (63, 65),
        (64, 64),
        (65, 63),
        (127, 129),
        (300, 170),
    ] {
        let frames = [
            draw(w, h, 1, 0),
            draw(w, h, 2, 0),
            draw(w, h, 2, 0),
            draw(w, h, 3, 5),
        ];
        check_stream(&frames, w, h, EncoderConfig::default());
        check_stream(
            &frames,
            w,
            h,
            EncoderConfig {
                cache_tiles: 0,
                scroll: false,
                ..EncoderConfig::default()
            },
        );
        check_stream(
            &frames,
            w,
            h,
            EncoderConfig {
                cache_tiles: 1,
                scroll: true,
                ..EncoderConfig::default()
            },
        );
        for cache_tiles in [0, 2048] {
            check_stream(
                &frames,
                w,
                h,
                EncoderConfig {
                    cache_tiles,
                    fast: true,
                    ..EncoderConfig::default()
                },
            );
        }
    }
}

/// The fast mode is exact too: on scrolls by any distance, on a few changed
/// rows, on new windows and on noise, with the window of old pixels sliding
/// many times, and it never grows the packet buffer.
#[test]
fn fast_mode_is_exact() {
    let (w, h) = (640, 480);
    let mut frames: Vec<Vec<u8>> = Vec::new();
    for i in 0..10 {
        frames.push(draw(w, h, 9, i * 37));
    }
    // A few rows change, as when typing.
    for i in 0..6 {
        let mut f = frames.last().unwrap().clone();
        let y = 100 + i * 3;
        for x in 40..(300 + i * 20) {
            let o = (y * w + x) * 4;
            f[o] = (x * 7 + i) as u8;
            f[o + 1] ^= 0x55;
        }
        frames.push(f);
    }
    // New windows, a scroll by more than a tile, by one row, and back.
    frames.push(draw(w, h, 21, 0));
    frames.push(draw(w, h, 22, 300));
    frames.push(draw(w, h, 22, 301));
    frames.push(draw(w, h, 22, 100));
    frames.push(draw(w, h, 9, 0));
    // Noise, which no match helps with.
    let mut r = Rng(5);
    frames.push((0..w * h * 4).map(|_| r.next() as u8).collect());
    for i in 0..12 {
        frames.push(draw(w, h, 30 + i as u64, i * 5));
    }
    let fast = EncoderConfig {
        fast: true,
        ..EncoderConfig::default()
    };
    let small = check_stream(&frames, w, h, EncoderConfig::default());
    let big = check_stream(&frames, w, h, fast);
    assert!(big > small, "the fast mode trades size for time");
    check_stream(
        &frames,
        w,
        h,
        EncoderConfig {
            scroll: false,
            cache_tiles: 0,
            ..fast
        },
    );
    // Scrolled rows are found in the screen the viewer had.
    let mut enc = Encoder::new(fast);
    let mut out = Vec::new();
    let mut moved = 0;
    for f in &frames[..10] {
        let frame = Frame::new(f, w as u32, h as u32, w * 4, PixelFormat::Bgrx);
        moved += enc.encode(&frame, &mut out).unwrap().moved;
    }
    assert!(moved > 0, "no tile took rows from a scroll");
}

#[test]
fn scrolling_is_copied() {
    let (w, h) = (640, 480);
    let frames: Vec<_> = (0..12).map(|i| draw(w, h, 9, i * 37)).collect();
    let mut enc = Encoder::new(EncoderConfig::default());
    let mut dec = Decoder::new();
    let mut out = Vec::new();
    let mut copied = 0;
    for f in &frames {
        let st = enc
            .encode(
                &Frame::new(f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
                &mut out,
            )
            .unwrap();
        copied += st.copied;
        dec.decode(&out).unwrap();
        rgb_eq(f, w, h, w * 4, PixelFormat::Bgrx, dec.pixels());
    }
    assert!(copied > 300, "only {copied} tiles copied");
}

#[test]
fn windows_come_back_from_the_cache() {
    let (w, h) = (512, 384);
    let a = draw(w, h, 1, 0);
    let b = draw(w, h, 2, 300);
    let frames = [a.clone(), b.clone(), a.clone(), b, a];
    let mut enc = Encoder::new(EncoderConfig::default());
    let mut dec = Decoder::new();
    let mut out = Vec::new();
    let mut sizes = Vec::new();
    for f in &frames {
        let st = enc
            .encode(
                &Frame::new(f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
                &mut out,
            )
            .unwrap();
        sizes.push((st.bytes, st.cached));
        dec.decode(&out).unwrap();
        rgb_eq(f, w, h, w * 4, PixelFormat::Bgrx, dec.pixels());
    }
    assert!(sizes[2].0 < sizes[0].0 / 20, "{sizes:?}");
    assert!(sizes[4].1 > 0, "{sizes:?}");
}

#[test]
fn noise_never_grows_much() {
    let (w, h) = (256, 256);
    let mut r = Rng(5);
    let f: Vec<u8> = (0..w * h * 4).map(|_| r.next() as u8).collect();
    let mut enc = Encoder::new(EncoderConfig::default());
    let mut out = Vec::with_capacity(max_packet_len(w as u32, h as u32));
    let st = enc
        .encode(
            &Frame::new(&f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
            &mut out,
        )
        .unwrap();
    assert!(st.bytes <= w * h * 3 + 16 * 40, "{}", st.bytes);
    let mut dec = Decoder::new();
    dec.decode(&out).unwrap();
    rgb_eq(&f, w, h, w * 4, PixelFormat::Bgrx, dec.pixels());
}

#[test]
fn stride_format_dirty_and_resize() {
    let (w, h, stride) = (200, 150, 900);
    let mut a = vec![0u8; stride * h];
    let pic = draw(w, h, 4, 0);
    for y in 0..h {
        a[y * stride..y * stride + w * 4].copy_from_slice(&pic[y * w * 4..(y + 1) * w * 4]);
    }
    let mut enc = Encoder::new(EncoderConfig::default());
    let mut dec = Decoder::new();
    let mut out = Vec::new();
    let f = Frame::new(&a, w as u32, h as u32, stride, PixelFormat::Rgbx);
    enc.encode(&f, &mut out).unwrap();
    dec.decode(&out).unwrap();
    rgb_eq(&a, w, h, stride, PixelFormat::Rgbx, dec.pixels());
    // A change inside the dirty rectangle is found.
    a[70 * stride + 100 * 4] ^= 0xFF;
    let dirty = [Rect {
        x: 90,
        y: 60,
        width: 20,
        height: 20,
    }];
    let f = Frame {
        dirty: Some(&dirty),
        ..Frame::new(&a, w as u32, h as u32, stride, PixelFormat::Rgbx)
    };
    let st = enc.encode(&f, &mut out).unwrap();
    assert_eq!(st.literal + st.cached, 1);
    dec.decode(&out).unwrap();
    rgb_eq(&a, w, h, stride, PixelFormat::Rgbx, dec.pixels());
    // A new size starts over with a key packet.
    let b = draw(90, 40, 8, 0);
    let st = enc
        .encode(&Frame::new(&b, 90, 40, 360, PixelFormat::Bgrx), &mut out)
        .unwrap();
    assert!(st.key);
    assert!(dec.decode(&out).unwrap().resized);
    rgb_eq(&b, 90, 40, 360, PixelFormat::Bgrx, dec.pixels());
}

#[test]
fn bad_frames_and_packets() {
    let mut enc = Encoder::new(EncoderConfig::default());
    let mut out = Vec::new();
    let px = vec![0u8; 100];
    assert_eq!(
        enc.encode(&Frame::new(&px, 10, 10, 40, PixelFormat::Bgrx), &mut out),
        Err(Error::BadFrame)
    );
    assert_eq!(
        enc.encode(&Frame::new(&px, 5, 5, 16, PixelFormat::Bgrx), &mut out),
        Err(Error::BadFrame)
    );
    assert_eq!(
        enc.encode(&Frame::new(&px, 0, 5, 16, PixelFormat::Bgrx), &mut out),
        Err(Error::BadFrame)
    );
    assert!(
        Encoder::try_new(EncoderConfig {
            cache_tiles: 3,
            scroll: true,
            ..EncoderConfig::default()
        })
        .is_err()
    );
    let mut dec = Decoder::new();
    assert_eq!(dec.decode(&[]), Err(Error::Corrupt));
    assert_eq!(dec.decode(&[0, 1, 2]), Err(Error::NeedKey));
    assert_eq!(
        dec.decode(&[1, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0]),
        Err(Error::Corrupt)
    );
}

/// Every truncation and many corruptions of real packets are refused or
/// decoded as something, never a panic or a hang.
#[test]
fn damaged_packets_do_not_panic() {
    let (w, h) = (200, 130);
    let frames: Vec<_> = (0..4)
        .map(|i| draw(w, h, 1 + (i % 2), i as usize * 13))
        .collect();
    for fast in [false, true] {
        damage(&frames, w, h, fast);
    }
}

fn damage(frames: &[Vec<u8>], w: usize, h: usize, fast: bool) {
    let mut enc = Encoder::new(EncoderConfig {
        fast,
        ..EncoderConfig::default()
    });
    let mut packets = Vec::new();
    for f in frames {
        let mut out = Vec::new();
        enc.encode(
            &Frame::new(f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
            &mut out,
        )
        .unwrap();
        packets.push(out);
    }
    let mut r = Rng(77);
    for round in 0..3000 {
        let mut dec = Decoder::new();
        for (k, p) in packets.iter().enumerate() {
            let mut p = p.clone();
            if k == round % packets.len() {
                match r.next() % 3 {
                    0 => p.truncate(r.next() as usize % p.len()),
                    1 => {
                        let i = r.next() as usize % p.len();
                        p[i] ^= 1 << (r.next() % 8);
                    }
                    _ => {
                        for _ in 0..8 {
                            let i = r.next() as usize % p.len();
                            p[i] = r.next() as u8;
                        }
                    }
                }
            }
            let _ = dec.decode(&p);
        }
    }
}

/// Small screens made of a few repeating bytes, as the fuzzer makes them:
/// every mix of options comes out exact.
#[test]
fn random_small_screens() {
    let mut r = Rng(2024);
    for round in 0..400 {
        let w = 1 + r.next() as usize % 150;
        let h = 1 + r.next() as usize % 150;
        let seed: Vec<u8> = (0..1 + r.next() as usize % 600)
            .map(|_| (r.next() % [2, 7, 256][round % 3]) as u8)
            .collect();
        let frames: Vec<Vec<u8>> = (0..5)
            .map(|k| {
                (0..w * h * 4)
                    .map(|i| seed[(i + k * 7 * (round % 4)) % seed.len()])
                    .collect()
            })
            .collect();
        check_stream(
            &frames,
            w,
            h,
            EncoderConfig {
                cache_tiles: [0, 1, 16, 2048][round % 4],
                scroll: round % 5 != 0,
                fast: round % 2 == 0,
                ..EncoderConfig::default()
            },
        );
    }
}

/// Noise too narrow to be taken for a photo: the fast coder gives up
/// guessing and sends the rest as it is, within the promised size.
#[test]
fn fast_mode_gives_up_on_noise() {
    let mut r = Rng(11);
    for (w, h) in [(7, 700), (64, 7), (3, 3), (71, 130)] {
        let mut frames: Vec<Vec<u8>> = (0..3)
            .map(|_| (0..w * h * 4).map(|_| r.next() as u8).collect())
            .collect();
        frames.push(draw(w, h, 1, 0));
        frames.push(draw(w, h, 1, 3));
        let fast = EncoderConfig {
            fast: true,
            ..EncoderConfig::default()
        };
        let total = check_stream(&frames, w, h, fast);
        assert!(total < 5 * (w * h * 3 + 600 * (h / 64 + 1)), "{total}");
    }
}

/// Screens that change as real ones do, a few things at a time: parts scroll
/// up and down, move, come back, turn into photos or are cleared.
#[test]
fn random_edits() {
    let mut r = Rng(77);
    for round in 0..60 {
        let w = 60 + r.next() as usize % 340;
        let h = 60 + r.next() as usize % 340;
        let mut frames = vec![draw(w, h, round as u64, 0)];
        for k in 0..14 {
            let mut f = frames[frames.len() - 1].clone();
            for _ in 0..1 + r.next() % 3 {
                let (x0, y0) = (r.next() as usize % w, r.next() as usize % h);
                let x1 = (x0 + 1 + r.next() as usize % w).min(w);
                let y1 = (y0 + 1 + r.next() as usize % h).min(h);
                // Often whole tiles, so that they are copied as such.
                let (x0, x1) = match r.next() % 3 {
                    0 => (0, w),
                    1 => (x0 / 64 * 64, x1.next_multiple_of(64).min(w)),
                    _ => (x0, x1),
                };
                let from = f.clone();
                let other = &frames[r.next() as usize % frames.len()];
                let what = r.next() % 6;
                let by = 1 + r.next() as usize % 100;
                let tint = r.next();
                for y in y0..y1 {
                    for x in x0..x1 {
                        let at = |f: &[u8], y: usize| {
                            let o = (y * w + x) * 4;
                            [f[o], f[o + 1], f[o + 2], 0]
                        };
                        let v = match what {
                            0 => at(&from, (y + by).min(h - 1)),
                            1 => at(&from, y.saturating_sub(by)),
                            2 => at(other, y),
                            3 => tint.to_le_bytes(),
                            4 => {
                                let n = r.next() as usize % (1 + by / 8);
                                [(x + n) as u8, (y * 2 + n) as u8, (x + y) as u8, 0]
                            }
                            _ => at(other, (y + by) % h),
                        };
                        let o = (y * w + x) * 4;
                        f[o..o + 4].copy_from_slice(&v);
                    }
                }
            }
            if k == 9 {
                f = frames[0].clone();
            }
            frames.push(f);
        }
        check_stream(
            &frames,
            w,
            h,
            EncoderConfig {
                cache_tiles: [2048, 16, 4, 0][round % 4],
                fast: round % 3 != 0,
                ..EncoderConfig::default()
            },
        );
    }
}
