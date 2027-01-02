//! Proves that warmed-up contexts do not allocate, in either direction, at
//! any level. From level 3 on, programs take memory of their own, and from
//! level 8 on so does sorting suffixes, which depends on the data: those
//! compressors are warm once they have seen the like of it. All others are
//! warm after one block of the full size. The counting allocator is per
//! process, so this has its own test binary with a single test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static CALLS: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: everything is passed on to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        // SAFETY: as the caller promises.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: as the caller promises.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        // SAFETY: as the caller promises.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        // SAFETY: as the caller promises.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Pseudo-random bytes.
fn noise(seed: u32, n: usize) -> Vec<u8> {
    let mut x = seed;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        (x >> 24) as u8
    };
    (0..n).map(|_| next()).collect()
}

/// Text, numbers, noise and runs: every kind of section.
fn sample(seed: u32) -> Vec<u8> {
    let dice = noise(seed, 60_000);
    let mut s = Vec::new();
    for (i, &d) in dice.iter().enumerate() {
        match d {
            0..200 => s.extend_from_slice(
                ["the ", "quick ", "brown ", "fox\n"][d as usize & 3].as_bytes(),
            ),
            200..240 => s.extend_from_slice(&(i as u32 * 3).to_le_bytes()),
            240..255 => s.extend_from_slice(&dice[i..(i + 40).min(dice.len())]),
            255 => s.extend(std::iter::repeat_n(b'-', 700)),
        }
    }
    s
}

/// Short messages that shrink by a few bytes, or just not.
fn scraps() -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    for n in [40, 300, 1000, 1500, 4000, 9000, 40_000] {
        for same in [0, 4, 8, 14, 20, 60] {
            let mut s = noise(n as u32 + same, n);
            let same = (same as usize).min(n / 2);
            s.copy_within(..same, n - same);
            all.push(s.iter().map(|b| b % 250).collect());
            all.push(s);
        }
    }
    all
}

/// A part of this program.
fn program(n: usize) -> Vec<u8> {
    let mut s = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    s.truncate(n);
    s
}

#[test]
fn warm_contexts_do_not_allocate() {
    let warm = sample(1);
    // Different data of the same size or less, and data that does not shrink.
    let mut inputs = vec![
        sample(2),
        noise(9, 300_000),
        vec![0; 100_000],
        b"tiny".to_vec(),
        program(warm.len()),
    ];
    for s in &mut inputs {
        s.truncate(warm.len());
    }
    // Short blocks have tables of their own.
    let short = [&warm[..60_000], &program(60_000)].map(<[u8]>::to_vec);
    let first = [warm.clone(), program(warm.len())];
    let first: Vec<_> = first.into_iter().chain(short).collect();
    inputs.extend(scraps());
    let mut out = vec![0u8; warm.len()];
    for level in pressa::MIN_LEVEL..=pressa::MAX_LEVEL {
        let mut c = pressa::Compressor::new(level);
        let mut d = pressa::Decompressor::new();
        let more = if level < 8 { &[] } else { &inputs[..] };
        for s in first.iter().chain(more).chain(&first) {
            let mut frame = Vec::with_capacity(pressa::compress_bound(s.len()));
            c.compress_into(s, &mut frame);
            d.decompress_to_slice(&frame, &mut out).unwrap();
        }
        for (i, s) in inputs.iter().enumerate() {
            let mut frame = Vec::with_capacity(pressa::compress_bound(s.len()));
            let before = CALLS.load(Relaxed);
            c.compress_into(s, &mut frame);
            let packed = CALLS.load(Relaxed);
            let n = d.decompress_to_slice(&frame, &mut out).unwrap();
            let after = CALLS.load(Relaxed);
            assert!(out[..n] == s[..], "level {level} input {i}");
            assert_eq!(packed - before, 0, "compress, level {level} input {i}");
            assert_eq!(after - packed, 0, "decompress, level {level} input {i}");
        }
        messages_do_not_allocate(level, &inputs);
        logs_do_not_allocate(level);
        patches_do_not_allocate(level);
    }
}

/// Messages on one connection that refer to those before them. Both sides are warm
/// once they have seen as much as they remember, and half as much again, or one
/// frame before this one.
fn messages_do_not_allocate(level: u32, inputs: &[Vec<u8>]) {
    let all = inputs.iter().flat_map(|s| s.chunks(5000));
    let most = if level < 8 { usize::MAX } else { 60 };
    let messages: Vec<&[u8]> = all.take(most).collect();
    let total: usize = messages.iter().map(|m| m.len()).sum();
    let room = Vec::with_capacity(4 * total + 1000);
    let mut e = pressa::stream::Encoder::new(room, level).history(16);
    for frame in 0..2 {
        for (i, m) in messages.iter().enumerate() {
            let before = CALLS.load(Relaxed);
            e.write_all(m).unwrap();
            e.flush().unwrap();
            let n = CALLS.load(Relaxed) - before;
            assert!(frame == 0 || n == 0, "level {level} message {i}: {n}");
        }
        e.end_frame().unwrap();
    }
    let frames = e.finish().unwrap();
    let mut d = pressa::stream::Decoder::new(&frames[..]);
    let mut out = [0; 5000];
    for frame in 0..2 {
        for (i, m) in messages.iter().enumerate() {
            let before = CALLS.load(Relaxed);
            d.read_exact(&mut out[..m.len()]).unwrap();
            let n = CALLS.load(Relaxed) - before;
            assert!(out[..m.len()] == **m);
            assert!(frame == 0 || n == 0, "level {level} message {i}: {n}");
        }
        assert_eq!(d.read(&mut out).unwrap(), 0);
        assert!(d.next_frame());
    }
}

/// A log of `n` lines.
fn log(seed: u32, n: usize) -> Vec<u8> {
    let dice = noise(seed, 4 * n);
    let lines = dice.chunks(4).enumerate().map(|(i, d)| match d[0] % 4 {
        0 => format!(
            "{} job {i} of user{} took {}ms\n",
            99_000 + 7 * i,
            d[1] % 9,
            d[2]
        ),
        1 => format!(
            "{} key {:02x}{:02x}{:02x}ab7c stored\n",
            99_001 + 7 * i,
            d[1],
            d[2],
            d[3]
        ),
        _ => format!(
            "{} GET /items/{} 200\n",
            99_002 + 7 * i,
            d[1] as u32 * d[2] as u32
        ),
    });
    lines.collect::<String>().into_bytes()
}

/// Logs that are split into columns, once there was one that is somewhat longer.
fn logs_do_not_allocate(level: u32) {
    let mut c = pressa::Compressor::new(level).logs(true);
    let mut d = pressa::Decompressor::new();
    let mut out = vec![0; 1 << 20];
    for (round, n) in [12_000, 10_000, 3000, 10_000].into_iter().enumerate() {
        let s = log(round as u32 + 1, n);
        let mut frame = Vec::with_capacity(pressa::compress_bound(s.len()));
        let before = CALLS.load(Relaxed);
        c.compress_into(&s, &mut frame);
        let packed = CALLS.load(Relaxed);
        let len = d.decompress_to_slice(&frame, &mut out).unwrap();
        let after = CALLS.load(Relaxed);
        assert!(out[..len] == s[..]);
        let calls = (packed - before, after - packed);
        assert!(round == 0 || calls == (0, 0), "level {level}: {calls:?}");
    }
}

/// Patches, once there was one between versions as long and as different.
fn patches_do_not_allocate(level: u32) {
    let text = sample(3);
    let mut edited = text.clone();
    edited.splice(70_000..90_000, sample(4).drain(..30_000));
    edited.drain(5000..5100);
    let code = program(text.len());
    let mut moved = code.clone();
    moved.splice(9000..9000, noise(5, 64));
    moved.chunks_mut(100).for_each(|c| c[0] ^= 1);
    let pairs = [[text, edited], [code, moved]];
    let mut e = pressa::patch::Encoder::new(level);
    let mut d = pressa::patch::Decoder::new();
    let (mut patch, mut out) = (Vec::with_capacity(1 << 20), vec![0; 1 << 20]);
    for round in 0..2 {
        for [old, new] in &pairs {
            patch.clear();
            let before = CALLS.load(Relaxed);
            e.encode_into(old, new, &mut patch);
            let n = d.decode_to_slice(old, &patch, &mut out).unwrap();
            let calls = CALLS.load(Relaxed) - before;
            assert!(out[..n] == new[..]);
            assert!(round == 0 || calls == 0, "level {level}: {calls}");
        }
    }
}
