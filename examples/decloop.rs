// Times decompression of one file at one level: decloop FILE LEVEL RUNS
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let src = std::fs::read(&a[1]).unwrap();
    let opt = pressa::Options {
        level: a[2].parse().unwrap(),
        threads: 1,
        checksum: false,
        ..Default::default()
    };
    let enc = pressa::compress(&src, &opt);
    let mut out = Vec::with_capacity(src.len());
    let t = std::time::Instant::now();
    let runs: u32 = a[3].parse().unwrap();
    for _ in 0..runs {
        out.clear();
        pressa::decompress_into(&mut out, &enc, &opt).unwrap();
    }
    let s = t.elapsed().as_secs_f64() / runs as f64;
    println!("{:.1} MB/s", src.len() as f64 / 1e6 / s);
}
