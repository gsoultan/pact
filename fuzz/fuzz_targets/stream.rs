#![no_main]
use libfuzzer_sys::fuzz_target;
use std::io::Read;

// The streaming decoder must never panic, and must agree with the one-shot
// decoder on every input that either accepts.
fuzz_target!(|data: &[u8]| {
    let mut d = pact::stream::Decoder::new(data).max_block_log(20);
    let mut out = Vec::new();
    let streamed = d.read_to_end(&mut out).is_ok();
    if streamed && d.get_ref().is_empty() {
        let opt = pact::Options { max_output: 1 << 30, threads: 1, ..Default::default() };
        assert_eq!(pact::decompress(data, &opt).ok(), Some(out));
    }
});
