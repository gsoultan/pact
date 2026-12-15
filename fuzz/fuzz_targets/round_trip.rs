#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&level, src)) = data.split_first() else { return };
    let opt = pact::Options {
        level: 1 + level as u32 % pact::MAX_LEVEL,
        block_log: 16,
        threads: 1,
        ..Default::default()
    };
    let enc = pact::compress(src, &opt);
    assert_eq!(pact::decompress(&enc, &opt).unwrap(), src);
});
