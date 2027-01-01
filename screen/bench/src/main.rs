//! Compares pressa-screen with general compressors and with what Argus sends
//! today, on recorded screen sessions.
//!
//!   cargo run --release -- CORPUS_DIR [scenario ...]
//!
//! CORPUS_DIR holds one folder of PNG frames per scenario (see corpus.js).
//! Every codec gets the same frames in the same order, as a live session
//! would hand them over. Sizes are compared with the raw 24-bit pixels.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::time::{Duration, Instant};

use pressa_screen::{Decoder, Encoder, EncoderConfig, Frame, PixelFormat, max_packet_len};

struct Clip {
    name: String,
    w: usize,
    h: usize,
    /// BGRX frames.
    frames: Vec<Vec<u8>>,
}

fn load(dir: &Path) -> Clip {
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    let mut frames = Vec::new();
    let (mut w, mut h) = (0, 0);
    for f in files.iter().filter(|p| p.extension().is_some_and(|e| e == "png")) {
        let dec = png::Decoder::new(std::fs::File::open(f).unwrap());
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size()];
        let info = r.next_frame(&mut buf).unwrap();
        (w, h) = (info.width as usize, info.height as usize);
        let ch = info.color_type.samples();
        let mut bgrx = vec![0u8; w * h * 4];
        for (d, s) in bgrx.chunks_exact_mut(4).zip(buf.chunks_exact(ch)) {
            d.copy_from_slice(&[s[2], s[1], s[0], 0]);
        }
        frames.push(bgrx);
    }
    Clip { name: dir.file_name().unwrap().to_string_lossy().into(), w, h, frames }
}

struct Row {
    codec: String,
    bytes: usize,
    enc: Duration,
    dec: Duration,
    worst_enc: Duration,
}

fn ms(d: Duration, n: usize) -> f64 {
    d.as_secs_f64() * 1000.0 / n as f64
}

fn screen(c: &Clip, cfg: EncoderConfig, label: &str) -> Row {
    let mut enc = Encoder::new(cfg);
    let mut dec = Decoder::new();
    let mut out = Vec::with_capacity(max_packet_len(c.w as u32, c.h as u32));
    let (mut te, mut td, mut worst, mut bytes) = (Duration::ZERO, Duration::ZERO, Duration::ZERO, 0);
    let (mut sq, mut n) = (0.0f64, 0.0f64);
    for f in &c.frames {
        let frame = Frame::new(f, c.w as u32, c.h as u32, c.w * 4, PixelFormat::Bgrx);
        let t = Instant::now();
        let stats = enc.encode(&frame, &mut out).unwrap();
        let e = t.elapsed();
        if std::env::var("VERBOSE").is_ok() {
            eprintln!("{label} {stats:?} {:.2} ms", e.as_secs_f64() * 1000.0);
        }
        te += e;
        worst = worst.max(e);
        bytes += out.len();
        let t = Instant::now();
        dec.decode(&out).unwrap();
        td += t.elapsed();
        if cfg.picture_quality == 0 {
            // Exact, every pixel.
            for (s, d) in f.chunks_exact(4).zip(dec.pixels().chunks_exact(4)) {
                assert!(s[0] == d[2] && s[1] == d[1] && s[2] == d[0], "{}: pixels differ", c.name);
            }
        } else {
            for (s, d) in f.chunks_exact(4).zip(dec.pixels().chunks_exact(4)) {
                for k in 0..3 {
                    let e = s[2 - k] as f64 - d[k] as f64;
                    sq += e * e;
                }
            }
            n += c.w as f64 * c.h as f64 * 3.0;
        }
    }
    if n > 0.0 {
        let psnr = if sq == 0.0 { f64::INFINITY } else { 10.0 * (255.0f64 * 255.0 / (sq / n)).log10() };
        eprintln!("{} {label}: PSNR {psnr:.2} dB", c.name);
    }
    Row { codec: label.into(), bytes, enc: te, dec: td, worst_enc: worst }
}

/// A general compressor given each whole frame.
fn whole<E, D>(c: &Clip, label: &str, mut e: E, mut d: D) -> Row
where
    E: FnMut(&[u8]) -> Vec<u8>,
    D: FnMut(&[u8]) -> Vec<u8>,
{
    let (mut te, mut td, mut worst, mut bytes) = (Duration::ZERO, Duration::ZERO, Duration::ZERO, 0);
    for f in &c.frames {
        let rgb: Vec<u8> = f.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        let t = Instant::now();
        let z = e(&rgb);
        let el = t.elapsed();
        te += el;
        worst = worst.max(el);
        bytes += z.len();
        let t = Instant::now();
        let back = d(&z);
        td += t.elapsed();
        assert_eq!(back, rgb);
    }
    Row { codec: label.into(), bytes, enc: te, dec: td, worst_enc: worst }
}

/// A general compressor given each frame XORed with the one before: the
/// usual way to let a general codec see what did not change.
fn delta<E>(c: &Clip, label: &str, mut e: E) -> Row
where
    E: FnMut(&[u8]) -> Vec<u8>,
{
    let (mut te, mut worst, mut bytes) = (Duration::ZERO, Duration::ZERO, 0);
    let mut prev = vec![0u8; c.w * c.h * 3];
    for f in &c.frames {
        let rgb: Vec<u8> = f.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        let t = Instant::now();
        let x: Vec<u8> = rgb.iter().zip(&prev).map(|(a, b)| a ^ b).collect();
        let z = e(&x);
        let el = t.elapsed();
        te += el;
        worst = worst.max(el);
        bytes += z.len();
        prev = rgb;
    }
    Row { codec: label.into(), bytes, enc: te, dec: Duration::ZERO, worst_enc: worst }
}

/// What Argus sends today for exact pixels: 64-pixel tiles that changed,
/// moves for what scrolled, and each remaining tile as a 24-bit interleaved
/// RLE bitmap (rdp.CompressRect) with its 18-byte header. The scroll search
/// here is exhaustive and moves are counted as free, so this is a generous
/// model of it. `then` optionally compresses each packet again.
fn argus(c: &Clip, label: &str, mut then: Option<&mut dyn FnMut(&[u8]) -> Vec<u8>>) -> Row {
    const T: usize = 64;
    let (w, h) = (c.w, c.h);
    let cols = w.div_ceil(T);
    let rows = h.div_ceil(T);
    let st = std::collections::hash_map::RandomState::new();
    let row_hash = |f: &[u8], c0: usize, y: usize| {
        let mut hs = st.build_hasher();
        let x0 = c0 * T;
        hs.write(&f[(y * w + x0) * 4..(y * w + (x0 + T).min(w)) * 4]);
        hs.finish()
    };
    let (mut te, mut worst, mut bytes) = (Duration::ZERO, Duration::ZERO, 0);
    let mut prev: Option<&Vec<u8>> = None;
    let mut buf = Vec::new();
    for f in &c.frames {
        let t = Instant::now();
        let mut packet = Vec::new();
        for col in 0..cols {
            let cur: Vec<u64> = (0..h).map(|y| row_hash(f, col, y)).collect();
            let old: Option<Vec<u64>> = prev.map(|p| (0..h).map(|y| row_hash(p, col, y)).collect());
            let mut best = 0i64;
            if let Some(old) = &old {
                let mut at: HashMap<u64, Vec<usize>> = HashMap::new();
                for (y, &r) in old.iter().enumerate() {
                    at.entry(r).or_default().push(y);
                }
                let mut votes: HashMap<i64, usize> = HashMap::new();
                for (y, r) in cur.iter().enumerate() {
                    if old[y] == *r {
                        continue;
                    }
                    if let Some(ys) = at.get(r) {
                        if ys.len() < 4 {
                            for &y2 in ys {
                                *votes.entry(y2 as i64 - y as i64).or_default() += 1;
                            }
                        }
                    }
                }
                best = votes.into_iter().filter(|v| v.1 >= 8).max_by_key(|v| v.1).map_or(0, |v| v.0);
            }
            for ty in 0..rows {
                let (y0, y1) = (ty * T, (ty * T + T).min(h));
                if let Some(old) = &old {
                    if (y0..y1).all(|y| cur[y] == old[y]) {
                        continue;
                    }
                    if best != 0
                        && (y0 as i64 + best) >= 0
                        && (y1 as i64 + best) <= h as i64
                        && (y0..y1).all(|y| cur[y] == old[(y as i64 + best) as usize])
                    {
                        continue; // a move: free here
                    }
                }
                let x0 = col * T;
                let tw = T.min(w - x0);
                compress_rect(&mut buf, f, w * 4, x0, y0, tw, y1 - y0);
                packet.extend_from_slice(&[0u8; 18]);
                packet.extend_from_slice(&buf);
            }
        }
        let n = match then.as_mut() {
            Some(z) => z(&packet).len(),
            None => packet.len(),
        };
        let el = t.elapsed();
        te += el;
        worst = worst.max(el);
        bytes += n;
        prev = Some(f);
    }
    Row { codec: label.into(), bytes, enc: te, dec: Duration::ZERO, worst_enc: worst }
}

/// A port of Argus's rdp.CompressRect (internal/rdp/encode.go).
fn compress_rect(out: &mut Vec<u8>, fb: &[u8], stride: usize, x: usize, y: usize, width: usize, height: usize) {
    out.clear();
    let px = |r: usize, c: usize| {
        let o = (y + height - 1 - r) * stride + (x + c) * 4;
        u32::from_le_bytes([fb[o], fb[o + 1], fb[o + 2], 0])
    };
    let at = |i: usize| px(i / width, i % width);
    let above = |i: usize| px(i / width - 1, i % width);
    let order = |out: &mut Vec<u8>, reg: u8, mega: u8, n: usize| {
        if n < 32 {
            out.push(reg << 5 | n as u8);
        } else if n < 288 {
            out.extend_from_slice(&[reg << 5, (n - 32) as u8]);
        } else {
            out.extend_from_slice(&[mega, n as u8, (n >> 8) as u8]);
        }
    };
    let total = width * height;
    let mut lit: Option<usize> = None;
    let flush = |out: &mut Vec<u8>, lit: &mut Option<usize>, end: usize| {
        if let Some(s) = lit.take() {
            order(out, 4, 0xF4, end - s);
            for i in s..end {
                let v = at(i);
                out.extend_from_slice(&[v as u8, (v >> 8) as u8, (v >> 16) as u8]);
            }
        }
    };
    let mut last_bg = false;
    let mut i = 0;
    while i < total {
        if i >= width && !last_bg {
            let mut n = 0;
            while i + n < total && n < 0xFFFF && at(i + n) == above(i + n) {
                n += 1;
            }
            if n >= 2 {
                flush(out, &mut lit, i);
                order(out, 0, 0xF0, n);
                i += n;
                last_bg = true;
                continue;
            }
        }
        let v = at(i);
        let mut n = 1;
        while i + n < total && n < 0xFFFF && at(i + n) == v {
            n += 1;
        }
        if n >= 3 {
            flush(out, &mut lit, i);
            order(out, 3, 0xF3, n);
            out.extend_from_slice(&[v as u8, (v >> 8) as u8, (v >> 16) as u8]);
            i += n;
            last_bg = false;
            continue;
        }
        if lit.is_none() {
            lit = Some(i);
        }
        i += 1;
        last_bg = false;
        if i - lit.unwrap() == 0xFFFF {
            flush(out, &mut lit, i);
        }
    }
    flush(out, &mut lit, total);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = Path::new(args.first().expect("usage: pressa-screen-bench CORPUS_DIR [scenario ...]"));
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into())
        .collect();
    names.sort();
    if args.len() > 1 {
        names.retain(|n| args[1..].contains(n));
    }
    let quick = std::env::var("QUICK").is_ok();
    println!("scenario,codec,frames,raw_bytes,bytes,ratio,enc_ms_frame,worst_enc_ms,dec_ms_frame");
    for n in &names {
        let c = load(&dir.join(n));
        let raw = c.w * c.h * 3 * c.frames.len();
        let mut rows = vec![
            screen(&c, EncoderConfig::default(), "pressa-screen"),
            screen(&c, EncoderConfig { fast: true, ..EncoderConfig::default() }, "pressa-screen fast"),
            screen(&c, EncoderConfig { cache_tiles: 0, scroll: true, ..EncoderConfig::default() }, "pressa-screen no cache"),
            screen(&c, EncoderConfig { picture_quality: 85, ..EncoderConfig::default() }, "pressa-screen pictures q85"),
            screen(&c, EncoderConfig { picture_quality: 70, ..EncoderConfig::default() }, "pressa-screen pictures q70"),
            screen(&c, EncoderConfig { picture_quality: 85, sharpen_after: 10, ..EncoderConfig::default() }, "pressa-screen pictures q85 then exact after 10 still frames"),
        ];
        if !quick {
            rows.push(argus(&c, "argus today (tiles + RLE + moves)", None));
            let mut z = |p: &[u8]| zstd::bulk::compress(p, 3).unwrap();
            rows.push(argus(&c, "argus today + zstd-3", Some(&mut z)));
            rows.push(whole(&c, "zstd-1 per frame", |b| zstd::bulk::compress(b, 1).unwrap(), |z| zstd::bulk::decompress(z, 1 << 24).unwrap()));
            rows.push(whole(&c, "zstd-3 per frame", |b| zstd::bulk::compress(b, 3).unwrap(), |z| zstd::bulk::decompress(z, 1 << 24).unwrap()));
            rows.push(whole(&c, "zstd-19 per frame", |b| zstd::bulk::compress(b, 19).unwrap(), |z| zstd::bulk::decompress(z, 1 << 24).unwrap()));
            rows.push(whole(&c, "lz4 per frame", |b| lz4_flex::compress_prepend_size(b), |z| lz4_flex::decompress_size_prepended(z).unwrap()));
            let mut pc = pressa::Compressor::new(3);
            let mut pd = pressa::Decompressor::new();
            rows.push(whole(
                &c,
                "pressa-3 per frame",
                |b| {
                    let mut o = Vec::new();
                    pc.compress_into(b, &mut o);
                    o
                },
                |z| {
                    let mut o = vec![0; pressa::content_size(z).unwrap() as usize];
                    let n = pd.decompress_to_slice(z, &mut o).unwrap();
                    o.truncate(n);
                    o
                },
            ));
            rows.push(delta(&c, "zstd-3 on frame XOR previous", |b| zstd::bulk::compress(b, 3).unwrap()));
        }
        for r in rows {
            let f = c.frames.len();
            println!(
                "{},{},{},{},{},{:.1},{:.2},{:.2},{:.2}",
                c.name,
                r.codec,
                f,
                raw,
                r.bytes,
                raw as f64 / r.bytes as f64,
                ms(r.enc, f),
                r.worst_enc.as_secs_f64() * 1000.0,
                ms(r.dec, f)
            );
        }
    }
}
