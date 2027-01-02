//! Measures pressa levels on files, single-threaded by default, and prints CSV
//! in lzbench's column order so results line up with other codecs.
//!
//! ```text
//! pressabench [-levels 1,3,5] [-runs 3] [-druns 3] [-T 1] [-b 22] [-logs] file...
//! ```

use std::time::{Duration, Instant};

fn main() {
    let (mut levels, mut runs, mut threads) = ("1,2,3,4,5,6,7,8,9".to_string(), 3, 1);
    let mut dec_runs = 0;
    let (mut block_log, mut logs) = (0, false);
    let mut files = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-levels" => levels = args.next().expect("-levels needs a value"),
            "-runs" => {
                runs = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("-runs needs a number")
            }
            "-druns" => {
                dec_runs = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("-druns needs a number")
            }
            "-T" => {
                threads = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("-T needs a number")
            }
            "-b" => {
                block_log = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("-b needs a block size as a power of two, such as 22")
            }
            "-logs" => logs = true,
            _ => files.push(a),
        }
    }
    if dec_runs == 0 {
        dec_runs = runs;
    }
    println!(
        "Compressor name,Compression speed,Decompression speed,Original size,Compressed size,Ratio,Filename"
    );
    for f in &files {
        let src = std::fs::read(f).expect("read input");
        for l in levels.split(',') {
            let level: u32 = l.trim().parse().expect("bad level");
            let opt = pressa::Options {
                level,
                threads,
                checksum: false,
                block_log,
                logs,
                ..Default::default()
            };
            // Buffers are made and touched before the clock starts, as lzbench
            // does for the codecs it runs.
            let mut enc = vec![1; pressa::compress_bound(src.len())];
            let mut out = vec![1; src.len()];
            let (ct, dt);
            if threads == 1 {
                let c = pressa::Compressor::new(level).checksum(false);
                let mut c = c.logs(logs);
                if block_log > 0 {
                    c = c.block_log(block_log);
                }
                ct = best(runs, || {
                    enc.clear();
                    c.compress_into(&src, &mut enc);
                });
                let mut d = pressa::Decompressor::new();
                dt = best(dec_runs, || {
                    d.decompress_to_slice(&enc, &mut out).expect("decompress");
                });
            } else {
                ct = best(runs, || {
                    enc.clear();
                    pressa::compress_into(&mut enc, &src, &opt);
                });
                dt = best(dec_runs, || {
                    out.clear();
                    pressa::decompress_into(&mut out, &enc, &opt).expect("decompress");
                });
            }
            assert!(out == src, "round trip mismatch");
            let mb = src.len() as f64 / 1e6;
            let name = std::path::Path::new(f)
                .file_name()
                .unwrap()
                .to_string_lossy();
            println!(
                "pressa-rs -{level},{:.2},{:.2},{},{},{:.2},{name}",
                mb / ct.as_secs_f64(),
                mb / dt.as_secs_f64(),
                src.len(),
                enc.len(),
                100.0 * enc.len() as f64 / src.len() as f64
            );
        }
    }
}

fn best(n: usize, mut f: impl FnMut()) -> Duration {
    (0..n.max(1))
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .min()
        .unwrap()
}
