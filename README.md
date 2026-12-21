# pact

pact is a lossless compression library and command-line tool written in Rust.
Its goal is to beat today's best general-purpose codecs on the ratio and
speed trade-off, while keeping CPU and memory low. It is also meant to serve
real-time uses, such as screen sharing in Argus.

**Status: v0.3 work in progress.** The format can still change. The numbers
below are honest. At level 10 pact makes smaller output than zstd -19,
brotli -11 and xz -9, at the cost of slow decompression. At levels 1 to 9,
zstd is still ahead at equal speed.

## Use

```toml
[dependencies]
pact = { git = "https://github.com/gsoultan/pact" }
```

```rust
// One-off, using every core.
let frame = pact::compress(&data, &pact::Options::level(3));
let data = pact::decompress(&frame, &pact::Options::default())?;

// Hot loops: keep the contexts and buffers, and nothing is allocated after
// the first call.
let mut c = pact::Compressor::new(3);
let mut frame = Vec::with_capacity(pact::compress_bound(data.len()));
c.compress_into(&data, &mut frame);
let mut d = pact::Decompressor::new();
let n = d.decompress_to_slice(&frame, &mut out)?;
```

Streaming, for network transfer, pipes or data too large to hold in
memory, wraps any `std::io::Write` or `Read` and keeps one block in memory:

```rust
use std::io::{Read, Write};

let mut enc = pact::stream::Encoder::new(socket, 3).block_log(16);
enc.write_all(&message)?;
enc.flush()?;               // the receiver can now decode everything so far
let socket = enc.finish()?; // or enc.end_frame()? to start a new frame

let mut dec = pact::stream::Decoder::new(BufReader::new(socket)).max_block_log(20);
dec.read_to_end(&mut data)?;
```

`flush` ends the current block early, so a real-time sender can push each
message as soon as it is written. `end_frame` and `next_frame` send and read
one frame after another on a long-lived connection, reusing the buffers.
`max_block_log` caps how much memory an untrusted sender can make the
receiver use. Streamed frames are ordinary frames, so `pact::decompress`
reads them too.

```sh
cargo install --git https://github.com/gsoultan/pact
pact -l 3 file          # writes file.pact
pact -d file.pact       # writes file
tar c dir | pact - | ssh host 'pact -d - | tar x'   # streams, like gzip
```

Levels 1 (fastest) to 9 use the LZ engine and decompress at 700 to 850 MB/s.
Level 10 is a different engine for archives: it gives the smallest output
and decompresses at about 9 MB/s per core. Blocks are 4 MiB by
default (16 MiB at level 10) and independent, so the one-off functions use
every core. Each block carries a
CRC-32C unless turned off. The frame header stores the content size, so a
reader can size its buffer exactly, and decompression checks every length
before it writes. The only `unsafe` code is two copy routines in the decoder,
behind one bounds check; the decoders are fuzzed with cargo-fuzz.

## Screen sharing

[`screen/`](screen/) is a second crate, `pact-screen`: lossless compression
made for shared screens (changed tiles, scroll copies, a tile cache and a
pixel model that learns the screen's glyphs). On recorded full HD sessions it
sends 27 times fewer bytes than zstd on the same frames. See its README.

## Design

- **Container**: magic, version, then independent blocks with lengths and a
  checksum. See [docs/format.md](docs/format.md).
- **LZ engine** (`src/lz.rs`): LZ77 with three repeat offsets and backward
  extension. Level 1 uses one hash table; levels 2 to 4 use a double-fast
  finder (8-byte and 5-byte hash tables, greedy, immediate repeat checks);
  levels 5 to 9 use hash chains with lazy matching.
- **Level 10** (`src/bwt.rs`, `src/cm.rs`): each block is sorted with the
  Burrows-Wheeler transform (suffix array by SA-IS). Sorted text is mostly
  runs, so each byte is coded as a short chain of questions: is it the
  previous byte again, and if not, is it the byte from before this run?
  Five small counters answer each question, weighed by a mixer that learns
  as it goes. Only when both fail is the byte spelled out, as two 16-way
  choices from four adaptive frequency tables whose trust is also learned.
  A range coder writes the result. The decoder undoes the transform in
  eight interleaved walks. Level 10 uses about 10 MB for the model plus
  about 14 times the block size while compressing and 5 times while
  decompressing, per thread, and it allocates working memory per block,
  unlike levels 1 to 9. Smaller blocks (`block_log`) cut memory in
  proportion: 4 MiB blocks give 23.50% on Silesia in place of 22.93%.
- **Entropy**: literals use canonical Huffman in four independent streams
  (`src/huff.rs`), so the decoder runs them in parallel. Sequences use
  tANS (`src/fse.rs`) with all three tables and their extra bits in one
  stream, decoded and executed in a single pass.

Planned next:

1. Faster decoding: fewer refills in the sequence loop, a two-symbol
   Huffman table, and CPU-specific builds (BMI2) picked at run time.
2. Faster compression at level 1, and better ratio at levels 2 to 4 with a
   sliding window across blocks.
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
| lz4 1.11.0 | 47.32 | 678 | 3389 |
| zstd 1.6.0 -1 | 34.53 | 526 | 1465 |
| **pact -1** | 35.75 | 266 | 858 |
| **pact -2** | 32.84 | 235 | 810 |
| **pact -3** | 32.18 | 206 | 794 |
| zstd 1.6.0 -3 | 31.20 | 285 | 1315 |
| **pact -4** | 31.79 | 142 | 749 |
| **pact -5** | 31.12 | 83 | 716 |
| zstd 1.6.0 -5 | 29.60 | 132 | 1193 |
| **pact -9** | 30.07 | 14 | 778 |
| zstd 1.6.0 -9 | 27.87 | 58 | 614 |
| brotli 1.2.0 -5 | 28.10 | 45 | 348 |
| zstd 1.6.0 -19 | 24.93 | 1.9 | 735 |
| brotli 1.2.0 -11 | 23.82 | 0.6 | 374 |
| xz 5.8.4 -6 | 23.35 | 1.9 | 114 |
| xz 5.8.4 -9 | 23.01 | 1.6 | 114 |
| bsc 3.4.1 -m0 -e2 | 23.00 | 15.7 | 20.7 |
| bzip3 1.5.4 -5 | 22.29 | 10.0 | 8.6 |
| **pact -10** | 22.93 | 5.6 | 9.4 |
| **pact -10**, 4 threads | 22.93 | 18.7 | 32.2 |

What this says today: pact -10 makes smaller output than zstd -19,
brotli -11, xz -9 and bsc: 8.0% smaller than zstd -19 and 0.3% smaller than
xz -9. It decompresses at 9.4 MB/s on one core and 32 MB/s on four, so it
suits archives and not anything interactive; zstd does 735 MB/s. bzip3 is
2.8% smaller at the same decompression speed, and bsc is twice as fast at
nearly the same size. An earlier level 10 coder reached 22.27% but
decompressed at 1.9 MB/s; this one trades 0.66 points for 5 times the
speed. Compressors that go clearly smaller on this data (zpaq, paq8, cmix)
reach roughly 15% to 19% and are far slower; no general-purpose lossless
codec gets near a 20 times smaller file than zstd, because the data does
not hold that much redundancy.

For speed, zstd is still ahead. At the same speed zstd's
output is 1 to 1.5 points smaller, it compresses up to 2 times faster at
the fast end, and it decompresses about 1.6 times faster. Format v2 and the
double-fast levels moved pact from 90/574 MB/s at level 3 to 206/794 MB/s.
pact decompresses faster than brotli at every level, and faster than zstd
-9 and -19.

## Development

```sh
cargo test
cargo +nightly fuzz run decompress     # needs cargo-fuzz, run from fuzz/
cargo run --release --bin pactbench -- -levels 1,3,5 /path/to/silesia.tar
```

## License

Apache-2.0. See [LICENSE](LICENSE).
