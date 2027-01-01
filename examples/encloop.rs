// Times compression of one file: encloop FILE LEVEL RUNS
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let src = std::fs::read(&a[1]).unwrap();
    let mut c = pressa::Compressor::new(a[2].parse().unwrap()).checksum(false);
    let mut dst = Vec::with_capacity(pressa::compress_bound(src.len()));
    let runs: u32 = a[3].parse().unwrap();
    let mut best = f64::MAX;
    for _ in 0..runs {
        dst.clear();
        let t = std::time::Instant::now();
        c.compress_into(&src, &mut dst);
        best = best.min(t.elapsed().as_secs_f64());
    }
    println!(
        "{:.1} MB/s, {:.2}%",
        src.len() as f64 / 1e6 / best,
        100.0 * dst.len() as f64 / src.len() as f64
    );
}
