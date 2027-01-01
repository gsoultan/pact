#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let opt = pressa::Options { max_output: 1 << 22, threads: 1, ..Default::default() };
    let _ = pressa::decompress(data, &opt);
});
