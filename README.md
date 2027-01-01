# pressa

pressa is a lossless compression library and command-line tool written in Rust.
Its goal is to beat today's best general-purpose codecs on the ratio and
speed trade-off, while keeping CPU and memory low. It is also meant to serve
real-time uses, such as screen sharing in Argus.

**Status: v0.3 work in progress.** The format can still change. The numbers
below are honest, including the ones pressa loses.

On the Silesia corpus, one thread, each of levels 3 to 9 makes smaller output
than the zstd level it is meant to replace, compresses 1.1 to 2.4 times as fast
and decompresses 1.3 to 1.6 times as fast. Levels 1 and 2 match the size of lz4
and zstd -1 and decompress 1.1 and 1.4 times as fast, but compress about 5%
slower. Level 10 matches xz -9 in size and compresses 10 times as fast, but
decompresses at a quarter of its speed. On other data the picture is mixed:
source code and logs come out up to 4% larger than with
zstd at some levels. See [Benchmark](#benchmark).

## Use

```toml
[dependencies]
pressa = { git = "https://github.com/gsoultan/pressa" }
```

```rust
// One-off, using every core.
let frame = pressa::compress(&data, &pressa::Options::level(3));
let data = pressa::decompress(&frame, &pressa::Options::default())?;

// Hot loops: keep the contexts and buffers, and nothing is allocated after
// the first call.
let mut c = pressa::Compressor::new(3);
let mut frame = Vec::with_capacity(pressa::compress_bound(data.len()));
c.compress_into(&data, &mut frame);
let mut d = pressa::Decompressor::new();
let n = d.decompress_to_slice(&frame, &mut out)?;
```

Streaming, for network transfer, pipes or data too large to hold in
memory, wraps any `std::io::Write` or `Read` and keeps one block in memory:

```rust
use std::io::{Read, Write};

let mut enc = pressa::stream::Encoder::new(socket, 3).block_log(16);
enc.write_all(&message)?;
enc.flush()?;               // the receiver can now decode everything so far
let socket = enc.finish()?; // or enc.end_frame()? to start a new frame

let mut dec = pressa::stream::Decoder::new(BufReader::new(socket)).max_block_log(20);
dec.read_to_end(&mut data)?;
```

`flush` ends the current block early, so a real-time sender can push each
message as soon as it is written. `end_frame` and `next_frame` send and read
one frame after another on a long-lived connection, reusing the buffers.
`max_block_log` caps how much memory an untrusted sender can make the
receiver use. Streamed frames are ordinary frames, so `pressa::decompress`
reads them too.

```sh
cargo install pressa
pressa -l 3 file          # writes file.pressa
pressa -d file.pressa     # writes file
tar c dir | pressa - | ssh host 'pressa -d - | tar x'   # streams, like gzip
```

pressa used to be called pact. The frame format did not change, and frames still
begin with `PACT`, so either name's tool reads the other's files, and `pressa -d`
turns `file.pact` into `file`.

Levels 1 (fastest) to 9 use the LZ engine and decompress at 1.4 to 3.6 GB/s per
core. Level 10 is a different engine for archives: it makes smaller output and
decompresses at about 30 MB/s per core. Blocks are independent, so the
one-off functions use every core. They are 4 MiB at levels 1 to 4, 8 MiB at 5
and 6, 16 MiB at 7, 8 and 10, and 32 MiB at 9, unless `block_log` says
otherwise. Each
block carries a CRC-32C unless turned off. The frame header stores the content
size, so a reader can size its buffer exactly.

**Memory.** A context keeps its memory between calls, and a warm one allocates
nothing in either direction; a test with a counting allocator checks that at
every level. Levels 8 to 10 sort suffixes, which takes working memory that
depends on the data, so those compressors are warm once they have seen similar
data; the others are warm after one full block. This is what a context holds:

| Level | Compressing | Compressing, 64 KiB blocks | Decompressing |
|---|---:|---:|---:|
| 1 | 1.0 MB | 1.0 MB | 0.8 MB |
| 2 | 1.1 MB | 1.1 MB | 0.8 MB |
| 3 | 2.0 MB | 2.0 MB | 0.8 MB |
| 4 | 2.3 MB | 1.5 MB | 0.8 MB |
| 5, 6 | 5.5 MB | 1.5 MB | 0.8 MB |
| 7 | 9.6 MB | 1.5 MB | 0.8 MB |
| 8 | 298 MB | 22 MB | 0.8 MB |
| 9 | 548 MB | 22 MB | 0.8 MB |
| 10 | 273 MB | 4.9 MB | 87 MB |

That is on top of the input and output, which the caller owns; the streaming
types also hold one block of each.

**Safety.** The hot loops of the LZ engine use `unsafe` for unaligned loads and
stores without bounds checks, and for code compiled for AVX2 and BMI2, which
is picked at run time and has a portable twin that gives the same result. Each
block of it states why it is in bounds. The decoder checks the sums of each
batch of 256 sequences before it copies, and falls back to checking every
sequence near the ends. The decoders and the round trip are fuzzed with
cargo-fuzz under AddressSanitizer in CI.

## Screen sharing

[`screen/`](screen/) is a second crate, `pressa-screen`: lossless compression
made for shared screens (changed tiles, scroll copies, a tile cache and a
pixel model that learns the screen's glyphs). On recorded full HD sessions it
sends 34 times fewer bytes than zstd -3 on the same frames. See its README.

## Design

- **Container**: magic, version, then independent blocks with lengths and a
  checksum. See [docs/format.md](docs/format.md).
- **LZ engine** (`src/lz.rs`, `src/lzenc.rs`, `src/lzdec.rs`): LZ77 with three
  repeat offsets. A block is coded in chunks of about 256 KiB, and a chunk
  keeps literals, commands, lengths and offsets in streams of their own. A
  command is one byte that covers most sequences whole. The decoder first
  unpacks 256 commands into lengths and offsets without a branch on any of
  them, four at a time with AVX2 and BMI2, then checks their sums once, then
  copies.
- **Finding matches** (`src/near.rs`, `src/fast.rs`, `src/parse.rs`, `src/rows.rs`,
  `src/suffix.rs`, `src/optimal.rs`):

  | Level | Method | Table |
  |---|---|---:|
  | 1 | an encoder of its own: one candidate per position, offsets under 64 KiB, the last offset tried at 29 positions at once, nothing entropy coded | 32 KB |
  | 2 | one candidate per position, and the next position's too before a match is taken | 64 KB |
  | 3 | a long and a short candidate per position | 768 KB |
  | 4 to 7 | rows of 4, 8, 16 and 32 recent positions with the same hash, compared at once by a tag kept beside each | 1, 4, 4 and 8 MB |
  | 8, 9 | a suffix array gives the nearest match of every length, and a price-based search picks the cheapest path, once or twice, and now and then from a second starting point | about 16 to 18 times the block |

- **Level 10** (`src/bwt.rs`, `src/cm.rs`): each block is sorted with the
  Burrows-Wheeler transform. The sort puts a third of the suffixes in order
  by comparing eight bytes at a time, then places the rest from those in two
  sweeps that fetch text ahead of use (SA-IS); repeats too long for that are
  sorted as a smaller string, so the time stays
  in proportion on any input. Sorted text is mostly
  runs, so it is coded a run at a time: is it the byte from before the last
  run, if not which byte, and how long is the run. A small logistic mixer
  predicts the first answer; the byte and the length are 16-way symbols
  predicted by four adaptive frequency rows whose trust is learned as they
  go. rANS writes the result. The model takes under 2 MB per block, so it
  stays in a server core's second-level cache; that alone made the coder a
  third faster. The decoder undoes the transform in eight interleaved
  walks, two bytes per memory lookup. Level 10 uses about 3 MB for the
  model plus about 16 times the block size while compressing and 5 times
  while decompressing, per thread. Both keep
  that memory between blocks. Smaller blocks (`block_log`) cut memory in
  proportion: 4 MiB blocks give 23.55% on Silesia in place of 22.98%.
- **Entropy** (`src/huff.rs`): canonical Huffman with codes of at most 11 bits
  for all four streams, each cut into eight interleaved parts, so the decoder
  always has eight symbols in flight and takes two per lookup when codes are
  short. With AVX2 the encoder writes all eight at once. Level 2 fits the codes
  of long streams to a sample, which makes its output 0.13% larger on Silesia.
  Asymmetric numeral systems in place of Huffman would save under 1% of the
  output there, and would cost speed.

Planned next:

1. Level 9 against xz and brotli -11: their context modelling of literals is
   worth 3 to 6%, and only level 10 makes up for that today.
2. A sliding window across blocks for levels 1 to 5.
3. Filters for executables and tables.

## Benchmark

One thread on an Intel Xeon at 2.30 GHz with 4 cores, one program at a time.
The rivals are C or C++ builds measured with lzbench, except s2, which is Go
with assembly and ran in a small program of its own. pressa is measured with
`pressabench`, in the same way: buffers and contexts are made before the clock
starts, and checksums are off, as they are for the rivals. Speeds are MB/s of
input. All results are in [bench/results.csv](bench/results.csv), with the
number of rounds behind each. A round takes the best of two runs, programs took
turns, and the figures are medians. The rivals slower than 4 MB/s, xz, brotli
-11 and bzip3 had one or two rounds. This machine's speed drifts by 5% or so,
and by more for whatever leans on the third-level cache.

### Silesia

The [Silesia corpus](https://sun.aei.polsl.pl/~sdeor/index.php?page=silesia) as
one tar, 211,957,760 bytes.

| Codec | Ratio (% of input) | Compress MB/s | Decompress MB/s |
|---|---:|---:|---:|
| lz4 1.11.0 --fast -3 | 50.08 | 743 | 3347 |
| snappy 1.3.1 | 47.86 | 639 | 1296 |
| lz4 1.11.0 | 47.32 | 669 | 3167 |
| **pressa -1** | 47.00 | 636 | 3563 |
| misa77 0.9.0 -1 | 46.74 | 408 | 4691 |
| zxc 1.1.0 -3 | 46.40 | 289 | 3984 |
| s2 1.21.0 fast | 45.89 | 663 | 1691 |
| s2 1.21.0 better | 40.65 | 337 | 1386 |
| misa77 0.9.0 -4 | 40.33 | 65 | 5031 |
| lzav 7.2 -1 | 39.23 | 514 | 2174 |
| s2 1.21.0 best | 36.88 | 21 | 1388 |
| lz4hc 1.11.0 -9 | 36.75 | 38 | 3382 |
| zstd 1.6.0 -1 | 34.53 | 520 | 1444 |
| **pressa -2** | 34.48 | 491 | 2024 |
| libdeflate 1.26 -6 | 31.85 | 107 | 983 |
| zstd 1.6.0 -3 | 31.20 | 287 | 1279 |
| **pressa -3** | 30.77 | 327 | 1745 |
| zstd 1.6.0 -5 | 29.60 | 147 | 1228 |
| **pressa -4** | 28.98 | 162 | 1765 |
| zstd 1.6.0 -7 | 28.43 | 93 | 1213 |
| brotli 1.2.0 -5 | 28.10 | 51 | 461 |
| **pressa -5** | 28.00 | 106 | 1614 |
| zstd 1.6.0 -9 | 27.87 | 64 | 1052 |
| **pressa -6** | 27.72 | 97 | 1527 |
| misa77ec 0.9.0 -11 | 27.40 | 46 | 2025 |
| zstd 1.6.0 -12 | 27.32 | 34 | 1085 |
| **pressa -7** | 27.04 | 40 | 1649 |
| zstd 1.6.0 -15 | 26.83 | 3.6 | 846 |
| zstd 1.6.0 -17 | 25.58 | 2.8 | 1113 |
| zstd 1.6.0 -19 | 24.93 | 2.2 | 950 |
| zstd 1.6.0 -22 | 24.67 | 1.5 | 966 |
| **pressa -8** | 24.65 | 5.2 | 1498 |
| **pressa -9** | 24.36 | 3.4 | 1368 |
| brotli 1.2.0 -11 | 23.82 | 0.6 | 360 |
| xz 5.8.4 -6 | 23.35 | 2.5 | 132 |
| xz 5.8.4 -9 | 23.01 | 1.8 | 123 |
| **pressa -10** | 22.98 | 18.7 | 32 |
| bzip3 1.5.4 -5 | 22.29 | 11.8 | 12.2 |

### Other data

Each cell compares pressa with the rival on that data: size, compression speed,
decompression speed. Below 0% and above 1x are in pressa's favour. The data are
the first 50 MB each of a Chromium binary, the Go source tree and a tar of npm
registry documents (JSON), and 4.5 MB of system and server logs from Loghub.

| | Silesia | Chromium binary | source code | JSON | logs |
|---|---|---|---|---|---|
| pressa -1 against lz4 | -0.7%, 0.95x, 1.12x | -13.3%, 0.90x, 1.03x | -2.9%, 1.04x, 1.05x | -7.1%, 1.15x, 0.94x | -6.0%, 0.99x, 0.96x |
| pressa -2 against zstd -1 | -0.2%, 0.94x, 1.40x | +2.2%, 0.97x, 1.39x | +0.6%, 1.02x, 1.36x | -1.0%, 1.00x, 1.08x | +3.8%, 0.99x, 1.48x |
| pressa -3 against zstd -3 | -1.4%, 1.14x, 1.36x | -5.0%, 1.24x, 1.32x | +1.8%, 1.18x, 1.34x | -0.1%, 1.16x, 1.10x | +0.2%, 1.08x, 1.46x |
| pressa -4 against zstd -5 | -2.1%, 1.10x, 1.44x | -9.6%, 0.92x, 1.26x | -0.9%, 1.06x, 1.44x | -2.2%, 1.22x, 1.13x | -5.9%, 0.99x, 1.48x |
| pressa -5 against zstd -7 | -1.5%, 1.14x, 1.33x | -6.8%, 1.06x, 1.26x | +1.2%, 1.20x, 1.29x | -0.4%, 1.10x, 1.09x | -0.3%, 1.19x, 1.31x |
| pressa -6 against zstd -9 | -0.5%, 1.51x, 1.45x | -6.8%, 1.11x, 1.30x | +2.4%, 1.24x, 1.40x | +0.0%, 1.12x, 1.15x | +3.0%, 1.19x, 1.29x |
| pressa -7 against zstd -12 | -1.0%, 1.17x, 1.52x | -7.4%, 1.17x, 1.36x | +1.0%, 1.22x, 1.47x | -1.4%, 1.24x, 1.08x | -1.2%, 1.44x, 1.22x |
| pressa -8 against zstd -19 | -1.1%, 2.41x, 1.58x | -3.7%, 3.05x, 1.39x | +2.8%, 1.95x, 1.62x | -0.6%, 1.75x, 1.16x | +0.9%, 1.83x, 1.53x |
| pressa -9 against zstd -19 | -2.3%, 1.56x, 1.44x | -3.2%, 2.05x, 1.38x | +1.0%, 1.34x, 1.64x | -0.3%, 1.32x, 1.09x | +0.9%, 1.32x, 1.52x |
| pressa -10 against xz -6 | -1.6%, 7.45x, 0.24x | +44.0%, 8.39x, 0.21x | +2.5%, 5.29x, 0.15x | -3.8%, 2.04x, 0.16x | +13.6%, 4.24x, 0.21x |

Of the 45 comparisons for levels 1 to 9, pressa's output is smaller in 31 and
larger in 13, it compresses at least as fast in 37, and it decompresses faster
in 43.

Random bytes and already compressed files grow by 0.01% at most. pressa passes
random bytes on at 1.7 to 3.2 GB/s at levels 1 to 7, about the same as zstd;
lz4 and s2 do about 6 GB/s.

### Where pressa loses

- **Compression at levels 1 and 2** is 5 to 6% slower than lz4 and zstd -1 on
  Silesia.
- **Decompression at any price**: misa77 decompresses 1.3 times as fast as
  pressa -1 at the same size, and zxc 1.1 times. misa77ec -11 decompresses 1.2
  times as fast as pressa -7 for 1.3% more bytes.
- **Source code and logs**: zstd's output is up to 4% smaller there. On source
  code it is partly that zstd's window slides over the whole input while each
  of pressa's blocks starts empty: 64 MiB blocks put pressa -9 ahead of zstd -19.
  On logs the cause is not known yet.
- **Size at the top**: brotli -11 and xz make smaller files than pressa -9, by 2%
  and 4 to 6% on Silesia. They decompress at a quarter and a tenth of its
  speed. pressa -10 is smaller than xz -6 on Silesia and JSON, but 2.5% larger
  on source code, 14% on logs and 44% on the Chromium binary.
- **Decompression at level 10**: 32 MB/s, a quarter of xz's speed. bzip3 is 3%
  smaller than pressa -10 at under half its speed.

### Why not 20 times better

No general-purpose lossless compressor can be 20 times better than these on
such data, on any of the three measures:

- **Decompression.** Copying memory, with no decompression at all, runs at 7
  GB/s on this machine. That is 2.2 times lz4's speed and 5 times zstd's.
- **Compression.** 20 times zstd -1 would be 10 GB/s, faster than reading the
  input and writing it somewhere else.
- **Size.** 20 times smaller than zstd -19 would be 1.2% of the input. The
  strongest compressors there are (zpaq, paq8, cmix) reach roughly 15% to 19%
  on Silesia, and are far slower. No known method gets near 1.2%.

Such factors exist only where a general compressor misses what the data is:
[`pressa-screen`](screen/) sends 34 times fewer bytes than zstd -3 for shared
screens.

## Development

```sh
cargo test
cargo +nightly fuzz run decompress     # needs cargo-fuzz, run from fuzz/
cargo run --release --bin pressabench -- -levels 1,3,5 /path/to/silesia.tar
```

To release, set `version` in `Cargo.toml`, merge to `main`, then push a matching
tag. The `release` workflow tests that commit and publishes it to crates.io:

```sh
git tag v0.3.0 && git push origin v0.3.0
```

## License

Apache-2.0. See [LICENSE](LICENSE).
