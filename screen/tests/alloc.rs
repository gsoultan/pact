//! Once warmed up, encoding and decoding allocate nothing.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use pressa_screen::{Decoder, Encoder, EncoderConfig, Frame, PixelFormat, max_packet_len};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is passed straight to the system allocator.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as ours.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: same contract as ours.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as ours.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn picture(w: usize, h: usize, shift: usize, seed: u32) -> Vec<u8> {
    let mut px = vec![0u8; w * h * 4];
    for (i, p) in px.chunks_exact_mut(4).enumerate() {
        let (x, y) = (i % w, i / w + shift);
        let v = if (x / 6 + y / 13) % 4 == 0 && (x * 7 + y * 3 + seed as usize) % 11 < 5 {
            30
        } else {
            235
        };
        let n = if x < 40 {
            ((x * 2654435761usize) ^ (y * 40503)) as u8
        } else {
            v
        };
        p.copy_from_slice(&[n, v, v, 0]);
    }
    px
}

#[test]
fn steady_state_allocates_nothing() {
    let (w, h) = (640, 400);
    let frames: Vec<Vec<u8>> = (0..16)
        .map(|i| picture(w, h, (i % 5) * 23, (i / 5) as u32))
        .collect();
    let lossy = EncoderConfig {
        picture_quality: 70,
        sharpen_after: 2,
        ..EncoderConfig::default()
    };
    let fast = EncoderConfig {
        fast: true,
        ..EncoderConfig::default()
    };
    let fast_lossy = EncoderConfig {
        fast: true,
        ..lossy
    };
    for cfg in [EncoderConfig::default(), lossy, fast, fast_lossy] {
        let mut enc = Encoder::new(cfg);
        let mut dec = Decoder::new();
        let mut out = Vec::with_capacity(max_packet_len(w as u32, h as u32));
        let run = |enc: &mut Encoder, dec: &mut Decoder, out: &mut Vec<u8>| {
            for (k, f) in frames.iter().enumerate() {
                if k == 9 {
                    enc.request_key();
                }
                enc.encode(
                    &Frame::new(f, w as u32, h as u32, w * 4, PixelFormat::Bgrx),
                    out,
                )
                .unwrap();
                dec.decode(out).unwrap();
            }
        };
        run(&mut enc, &mut dec, &mut out); // warm up: sizes, the scroll buffer
        let before = ALLOCS.load(Ordering::Relaxed);
        run(&mut enc, &mut dec, &mut out);
        run(&mut enc, &mut dec, &mut out);
        assert_eq!(ALLOCS.load(Ordering::Relaxed) - before, 0);
    }
}
