# pact

pact is a lossless compression library and command-line tool written in Rust.
Its goal is to beat today's best general-purpose codecs on the ratio and
speed trade-off, while keeping CPU and memory low. It is also meant to serve
real-time uses, such as screen sharing in Argus.

**Status: v0.2 work in progress.** The format can still change. The numbers
below are honest: pact does not beat zstd yet. They are the baseline that the
next versions are measured against.

## Use

```toml
[dependencies]
pact = { git = "https://github.com/gsoultan/pact" }
```

```rust
let frame = pact::compress(&data, &pact::Options::level(3));
let data = pact::decompress(&frame, &pact::Options::default())?;
```

```sh
cargo install --git https://github.com/gsoultan/pact
pact -l 3 file          # writes file.pact
pact -d file.pact       # writes file
```

Levels go from 1 (fastest) to 9 (smallest). Blocks are 4 MiB and
independent, so compression and decompression use every core by default
(`Options::threads`, or `-T` on the command line). Each block carries a
CRC-32C unless `checksum` is off. Decompression checks every length against
limits before it allocates, the crate has no `unsafe` code, and its decoders
are fuzzed with cargo-fuzz.

## Design

- **Container**: magic, version, then independent blocks with lengths and a
  checksum. See [docs/format.md](docs/format.md).
- **Balanced engine** (`src/lz.rs`): LZ77 with three repeat
  offsets, hash-chain match finding, lazy matching and backward extension.
- **Entropy** (`src/fse.rs`): table-based ANS (tANS) with two interleaved
  states, read through a 64-bit bit window so the decoder can overlap
  table lookups.

Planned next:

1. Faster decoding: four-stream Huffman for literals, wider copies, and
   larger windows across blocks.
2. Better ratio at the same speed: optimal parsing for the high levels and
   repeat-offset aware lazy matching.
3. Format-aware transforms (delta, field split, executable filters) and a
   lossless image path for screen content.

## Benchmark

Silesia corpus as one tar (211,957,760 bytes), one thread, on an Intel Xeon
at 2.30 GHz with 4 cores. The rivals are C builds measured with lzbench on
the same machine; pact is measured with `pactbench`, which prints the same
columns. Speeds are MB/s of input. Raw results are in [bench/](bench/).
The Rust port writes byte-identical frames to the earlier Go version, so
the ratios match it exactly.

| Codec | Ratio (% of input) | Compress MB/s | Decompress MB/s |
|---|---:|---:|---:|
| lz4 1.11.0 | 47.32 | 667 | 3182 |
| zstd 1.6.0 -1 | 34.53 | 513 | 1472 |
| **pact -1** | 35.76 | 188 | 532 |
| pact -1 (Go, v0.2) | 35.76 | 142 | 301 |
| libdeflate 1.26 -6 | 31.85 | 97 | 962 |
| zstd 1.6.0 -3 | 31.20 | 188 | 1273 |
| **pact -3** | 31.81 | 90 | 574 |
| pact -3 (Go, v0.2) | 31.81 | 60 | 330 |
| **pact -4** | 31.13 | 73 | 569 |
| zstd 1.6.0 -5 | 29.60 | 132 | 1193 |
| **pact -5** | 30.64 | 41 | 520 |
| **pact -9** | 30.08 | 11 | 461 |
| zstd 1.6.0 -9 | 27.87 | 58 | 614 |
| brotli 1.2.0 -5 | 28.10 | 45 | 348 |
| zstd 1.6.0 -19 | 24.93 | 1.9 | 735 |
| brotli 1.2.0 -11 | 23.82 | 0.6 | 374 |

What this says today: pact's ratio sits about 1 point behind zstd at the same
level. It compresses about 2 to 3 times slower and decompresses 2 to 2.5
times slower. It already decompresses faster than brotli at every level.
The ratio gap mostly comes from independent 4 MiB blocks and simple
parsing. Both gaps are the v0.3 targets.

## Development

```sh
cargo test
cargo +nightly fuzz run decompress     # needs cargo-fuzz, run from fuzz/
cargo run --release --bin pactbench -- -levels 1,3,5 /path/to/silesia.tar
```

## License

Apache-2.0. See [LICENSE](LICENSE).
