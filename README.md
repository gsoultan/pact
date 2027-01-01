# pressa

pressa is a lossless compression library and command-line tool written in Rust.
Its goal is to beat today's best general-purpose codecs on the ratio and
speed trade-off, while keeping CPU and memory low. It is also meant to serve
real-time uses, such as screen sharing in Argus.

**Status: v0.3 work in progress.** The format can still change. The numbers
below are honest, including the ones pressa loses.

Measured with one thread on five sets of data: the Silesia corpus, a program,
source code, JSON and logs:

- **pressa -1 against lz4**: files are 0.7% to 12% smaller. It compresses 1.3 to
  1.4 times as fast and decompresses 0.9 to 1.2 times as fast.
- **pressa -2 against zstd -1**: files are 0.8% to 2% smaller. It compresses 1.4
  to 1.6 times as fast and decompresses 1.15 to 1.6 times as fast.
- **pressa -3**, the default, **against zstd -3**: files are 0.6% to 21%
  smaller. It compresses 1.05 to 1.24 times as fast and decompresses 1.15 to 1.5
  times as fast.
- **pressa -9 against xz -9**: files are 2% to 13% smaller. It compresses 1.1 to
  3.1 times as fast and decompresses 3.4 to 7.6 times as fast.
- **pressa -9 against brotli -11** with its largest window: files are 2% to 20%
  smaller. It compresses 4 to 14 times as fast and decompresses 1.1 to 2.2 times
  as fast.

It does not win everywhere, and level 9 takes 0.9 GB to compress, or up to
1.5 GB for programs. See [Where pressa loses](#where-pressa-loses).

## Use

```toml
[dependencies]
pressa = { git = "https://github.com/gsoultan/pressa" }
```

```rust
// One-off, using every core.
let frame = pressa::compress(&data, &pressa::Options::level(3));
let data = pressa::decompress(&frame, &pressa::Options::default())?;

// Hot loops: keep the contexts and buffers, and nothing is allocated once they
// are warm.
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

pressa used to be called pact. Frames of that time began with `PACT`. They had
longer headers, and this version does not read them.

Levels 1 (fastest) to 8 decompress at 1.5 to 6 GB/s per core. Level 9 is for
files that are kept: it makes the smallest files for most data, and decompresses
at 0.4 to 2 GB/s. Level 10 makes each block in two ways, as level 9 does and with
an engine that sorts it, and keeps the sorted one if that is at least 1/64
smaller. That is so for plain text, where it can be 20% smaller; such blocks
decompress at only about 20 MB/s, the others as fast as at level 9. Levels 3 to 10 also recognize programs and filter them
first.

Blocks are independent, so the one-off functions use every core. They are 4 MiB
at levels 1 to 4, 8 MiB at 5 and 6, 16 MiB at 7, 8 and 10, and 64 MiB at 9,
unless `block_log` says otherwise. Each block carries a CRC-32C unless turned
off. The frame header stores the content size, so a reader can size its buffer
exactly.

**Memory.** A context keeps its memory between calls, and a warm one allocates
nothing in either direction; a test with a counting allocator checks that at
every level. Levels 8 to 10 sort suffixes, which takes working memory that
depends on the data, so those compressors are warm once they have seen similar
data; the others are warm after one full block. So is the memory for programs,
which is only taken when one comes by. This is what a context holds, with what
it holds after a program in brackets:

| Level | Compressing | 64 KiB blocks, after a program | Decompressing |
|---|---:|---:|---:|
| 1 | 0.6 MB | 0.6 MB | 0.1 MB |
| 2 | 1.4 MB | 1.4 MB | 0.1 MB |
| 3 | 2.3 MB (9 MB) | 2.4 MB | 0.1 MB (3 MB) |
| 4 | 2.7 MB (9 MB) | 2.1 MB | 0.1 MB (3 MB) |
| 5, 6 | 5.9 MB (19 MB) | 2.1 MB | 0.1 MB (6 MB) |
| 7 | 10 MB (35 MB) | 2.1 MB | 0.1 MB (13 MB) |
| 8 | 256 MB (281 MB) | 10 MB | 0.1 MB (13 MB) |
| 9 | 908 MB (1,009 MB) | 45 MB | 1.9 MB (52 MB) |
| 10 | 311 MB (336 MB) | 6 MB | 87 MB (99 MB) |

That is on top of the input and output, which the caller owns; the streaming
types also hold one block of each. From level 4 on, smaller blocks take less.

**Safety.** The hot loops of the LZ engine, of level 9 and of the filter for
programs use `unsafe` for unaligned loads and stores without bounds checks, and
for code compiled for AVX2 and BMI2, which is picked at run time and has a
portable twin that gives the same result. Each block of it states why it is in
bounds. The LZ decoder checks the sums of each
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
- **LZ engine** (`src/lz.rs`, `src/lzenc.rs`, `src/lzdec.rs`), levels 1 to 8:
  LZ77 with three repeat offsets. A block is coded in chunks of about 256 KiB,
  and a chunk keeps literals, commands, lengths and offsets in streams of their
  own. A command is one byte that covers most sequences whole. The decoder first
  unpacks 256 commands into lengths and offsets without a branch on any of
  them, four at a time with AVX2 and BMI2, then checks their sums once, then
  copies.
- **Finding matches** (`src/near.rs`, `src/fast.rs`, `src/parse.rs`,
  `src/rows.rs`, `src/suffix.rs`, `src/optimal.rs`):

  | Level | Method | Table |
  |---|---|---:|
  | 1 | an encoder of its own: one candidate per position, offsets under 64 KiB, the last offset tried at 29 positions at once, nothing entropy coded | 32 KB |
  | 2 | one candidate per position, and the next position's too before a match is taken | 64 KB |
  | 3 | a long and a short candidate per position, and one more look a byte further on after a long match | 640 KB |
  | 4 to 7 | rows of 4, 8, 16 and 32 recent positions with the same hash, compared at once by a tag kept beside each | 1, 4, 4 and 8 MB |
  | 8 | a suffix array gives the nearest match of every length, and a price-based search picks the cheapest path, once or twice, and now and then from a second starting point | about 15 times the block |
  | 9 | the same matches, from two bytes on; each part is searched twice, and the second time the four best ways to each position are kept | about 14 times the block |

- **Level 9** (`src/deep.rs`, `src/deepparse.rs`, `src/deepenc.rs`,
  `src/deepdec.rs`) finds matches like level 8, from two bytes on, and codes
  them with a model that learns as it goes. Every command, length byte, offset
  symbol and literal is two symbols of four bits, each predicted by the average
  of two adaptive frequency rows picked by what came before, and written with
  rANS. Literals in long runs gain the least from that and take the longest, so
  they stay Huffman coded. Three of the four streams are coded in four lanes,
  which lets the decoder work on several symbols at a time. A block does not
  start from nothing: the rows start from statistics that are typical, or for
  literals, from some that the block brings. Blocks of up to 128 KiB use level
  8's coder where that is about as small.
- **Filter for programs** (`src/filter.rs`), levels 3 to 10: finds x86 and
  ARM64 code and the tables of addresses beside it in each block. It turns the
  distances in calls and loads into addresses, and moves the operands of x86
  code into streams of their own. Decoding undoes it from the instructions
  themselves. It makes the Chromium binary about 15% smaller.
- **Level 10** (`src/lzp.rs`, `src/bwt.rs`, `src/cm.rs`) tries level 9's coder
  on each block, then sorts the block. For that, long repeats are taken out
  first. They are found by the four bytes before them,
  so they need no distances, and on JSON that leaves a tenth of the work. The
  rest is sorted with the Burrows-Wheeler transform. The sort puts a third of
  the suffixes in order by comparing eight bytes at a time, then places the rest
  from those in two sweeps that fetch text ahead of use (SA-IS); repeats too
  long for that are sorted as a smaller string, so the time stays in proportion
  on any input. It works in six bytes of memory for each byte of text. Sorted
  text is mostly runs, so it is coded a run at a time: the byte as eight yes/no
  answers and the length as one or two more. Each answer is predicted by
  counters in four contexts, a small logistic mixer learns which to trust, and
  an arithmetic coder writes the result. bzip3 asks eight questions for every
  byte of the sorted text. The decoder undoes the transform in eight interleaved
  walks, two bytes per memory lookup. That takes about 1.5 MB for the model plus
  8 times the block size while compressing and 6 times while decompressing, per
  thread, and level 9's coder 16 times more while compressing. Both keep that
  memory between blocks. Smaller blocks (`block_log`) cut memory in proportion.
- **Entropy** (`src/huff.rs`): canonical Huffman with codes of at most 11 bits
  for all four streams of levels 2 to 8, each cut into eight interleaved parts
  (two if it is short), so the decoder has eight symbols in flight, and takes
  two per lookup when codes are short. With AVX2 the encoder writes all eight at
  once. Level 2 fits the codes of long streams to a sample, which makes its
  output 0.13% larger on Silesia. Asymmetric numeral systems in place of Huffman
  would save under 1% of the output there, and would cost speed.

Planned next:

1. A sliding window across blocks for levels 1 to 5.

## Benchmark

One thread on an Intel Xeon at 2.30 GHz with 4 cores, one program at a time.
The rivals are C or C++ builds measured with lzbench, except s2, which is Go
with assembly and ran in a small program of its own. pressa is measured with
`pressabench`, in the same way: buffers and contexts are made before the clock
starts, and checksums are off, as they are for the rivals. Speeds are MB/s of
input. All results are in [bench/results.csv](bench/results.csv), with the
number of rounds behind each. A round takes the best of two runs, programs took
turns, and the figures are medians. Slow levels compress once in a round and
decompress three times. The fast levels had five rounds, the slower ones three
or more, and the slowest rivals (brotli -11, zstd -15, -17 and -22, bzip3) one
to three. This machine's speed drifts by 5% or so, and by more for
whatever leans on the third-level cache.

### Silesia

The [Silesia corpus](https://sun.aei.polsl.pl/~sdeor/index.php?page=silesia) as
one tar, 211,957,760 bytes.

| Codec | Ratio (% of input) | Compress MB/s | Decompress MB/s |
|---|---:|---:|---:|
| lz4 1.11.0 --fast -3 | 50.08 | 741 | 3241 |
| snappy 1.3.1 | 47.86 | 637 | 1273 |
| lz4 1.11.0 | 47.32 | 664 | 3079 |
| **pressa -1** | 47.00 | 922 | 3581 |
| misa77 0.9.0 -1 | 46.74 | 406 | 4629 |
| zxc 1.1.0 -3 | 46.40 | 288 | 4009 |
| s2 1.21.0 fast | 45.89 | 661 | 1680 |
| s2 1.21.0 better | 40.65 | 334 | 1381 |
| misa77 0.9.0 -4 | 40.33 | 65 | 4992 |
| lzav 7.2 -1 | 39.23 | 517 | 2134 |
| s2 1.21.0 best | 36.88 | 18.2 | 1356 |
| lz4hc 1.11.0 -9 | 36.75 | 38 | 3330 |
| zstd 1.6.0 -1 | 34.53 | 518 | 1420 |
| **pressa -2** | 34.24 | 721 | 2046 |
| libdeflate 1.26 -6 | 31.85 | 107 | 977 |
| zstd 1.6.0 -3 | 31.20 | 282 | 1269 |
| **pressa -3** | 30.60 | 313 | 1778 |
| zstd 1.6.0 -5 | 29.60 | 146 | 1224 |
| **pressa -4** | 28.76 | 161 | 1692 |
| zstd 1.6.0 -7 | 28.43 | 93 | 1183 |
| brotli 1.2.0 -5 | 28.10 | 58 | 460 |
| zstd 1.6.0 -9 | 27.87 | 69 | 1103 |
| **pressa -5** | 27.78 | 122 | 1584 |
| **pressa -6** | 27.51 | 84 | 1636 |
| misa77ec 0.9.0 -11 | 27.40 | 47 | 2004 |
| zstd 1.6.0 -12 | 27.32 | 34 | 1064 |
| zstd 1.6.0 -15 | 26.83 | 5.3 | 1083 |
| **pressa -7** | 26.82 | 42 | 1565 |
| zstd 1.6.0 -17 | 25.58 | 2.5 | 859 |
| zstd 1.6.0 -19 | 24.93 | 2.2 | 952 |
| zstd 1.6.0 -22 | 24.67 | 1.3 | 958 |
| **pressa -8** | 24.44 | 5.7 | 1470 |
| brotli 1.2.0 -11 | 23.82 | 0.6 | 396 |
| brotli 1.2.0 -d24 -11 | 23.48 | 0.5 | 313 |
| xz 5.8.4 -6 | 23.35 | 2.4 | 135 |
| xz 5.8.4 -9 | 23.01 | 1.6 | 115 |
| **pressa -10** | 22.76 | 19.0 | 32 |
| **pressa -9** | 22.46 | 3.8 | 448 |
| bzip3 1.5.4 -5 | 22.29 | 11.7 | 11.6 |

### Other data

Each cell compares pressa with the rival on that data: size, compression speed,
decompression speed. Below 0% and above 1x are in pressa's favour. The data are
the first 50 MB each of a Chromium binary, the Go source tree and a tar of npm
registry documents (JSON), and 4.5 MB of system and server logs from Loghub.

| | Silesia | Chromium binary | source code | JSON | logs |
|---|---|---|---|---|---|
| pressa -1 against lz4 | -0.7%, 1.39x, 1.16x | -12.1%, 1.31x, 1.05x | -1.7%, 1.39x, 1.06x | -9.0%, 1.42x, 0.93x | -5.3%, 1.33x, 0.95x |
| pressa -2 against zstd -1 | -0.8%, 1.39x, 1.44x | -1.5%, 1.53x, 1.39x | -1.4%, 1.36x, 1.37x | -1.2%, 1.61x, 1.16x | -2.1%, 1.38x, 1.62x |
| pressa -3 against zstd -3 | -1.9%, 1.11x, 1.40x | -20.7%, 1.24x, 1.30x | -0.6%, 1.15x, 1.39x | -1.4%, 1.21x, 1.15x | -4.1%, 1.05x, 1.50x |
| pressa -4 against zstd -5 | -2.8%, 1.10x, 1.38x | -22.4%, 1.24x, 1.34x | -0.9%, 1.08x, 1.43x | -2.2%, 1.23x, 1.16x | -5.9%, 1.01x, 1.50x |
| pressa -5 against zstd -7 | -2.3%, 1.32x, 1.34x | -20.3%, 1.59x, 1.40x | +1.2%, 1.20x, 1.32x | -0.4%, 1.11x, 1.11x | -0.3%, 1.19x, 1.27x |
| pressa -6 against zstd -9 | -1.3%, 1.22x, 1.48x | -20.4%, 1.58x, 1.45x | +2.4%, 1.23x, 1.41x | +0.0%, 1.14x, 1.13x | +3.0%, 1.18x, 1.30x |
| pressa -7 against zstd -12 | -1.9%, 1.24x, 1.47x | -20.5%, 1.80x, 1.37x | +1.0%, 1.19x, 1.41x | -1.4%, 1.28x, 1.02x | -1.2%, 1.31x, 1.26x |
| pressa -8 against zstd -19 | -2.0%, 2.53x, 1.54x | -18.7%, 4.23x, 1.72x | +2.8%, 2.10x, 1.56x | -0.6%, 2.11x, 1.14x | +0.9%, 1.95x, 1.49x |
| pressa -9 against zstd -22 | -8.9%, 2.81x, 0.47x | -25.3%, 4.25x, 0.59x | -4.5%, 2.88x, 0.56x | -7.1%, 4.81x, 0.59x | -13.6%, 2.90x, 0.39x |
| pressa -9 against brotli -d24 -11 | -4.3%, 7.03x, 1.43x | -20.1%, 14.54x, 1.42x | -1.8%, 6.65x, 1.16x | -1.6%, 4.22x, 2.25x | -7.1%, 9.21x, 1.09x |
| pressa -9 against xz -9 | -2.4%, 2.35x, 3.90x | -13.4%, 3.09x, 4.00x | -2.5%, 1.62x, 3.41x | -7.1%, 1.08x, 7.65x | -11.7%, 1.10x, 3.52x |
| pressa -10 against xz -9 | -1.1%, 11.87x, 0.28x | +9.4%, 12.18x, 0.28x | +4.3%, 7.56x, 0.18x | -3.9%, 3.06x, 0.17x | +13.6%, 4.47x, 0.21x |
| pressa -10 against bzip3 1.5.4 -5 | +2.1%, 1.62x, 2.78x | -23.3%, 2.05x, 2.81x | +2.1%, 1.38x, 2.02x | +2.3%, 0.49x, 1.00x | +3.4%, 1.06x, 1.70x |

Levels 1 to 8 make smaller files than their zstd or lz4 rival in 33 of the 40
comparisons, compress faster in all 40 and decompress faster in 38. Level 9 wins
on size and both speeds against brotli -11 and xz -9 on all five sets. xz's
slower setting -9e makes files that are 0.2% to 6% smaller than -9, still larger
than pressa -9's. brotli has the two windows lzbench offers, 4 MiB and 16 MiB
(-d24).

Random bytes and already compressed files grow by 0.01% at most. pressa passes
random bytes on at 1.5 to 4.2 GB/s at levels 1 to 7. zstd does 1.5 to 3.4 GB/s,
lz4 about 7 and s2 at its fastest 6.5.

### Where pressa loses

- **Source code at levels 5 to 8 and logs at 6 and 8**: zstd's files are up to
  3% smaller there. JSON at level 6 is a draw.
- **Decompression at any price**: on Silesia misa77 -1 decompresses 1.3 times as
  fast as pressa -1 and zxc 1.1 times, both with slightly smaller files but less
  than half the compression speed. misa77 -4 decompresses 1.4 times as fast as
  pressa -1 with 14% smaller files, but compresses at 65 MB/s. misa77ec -11
  decompresses 1.3 times and compresses 1.1 times as fast as pressa -7, for 2%
  larger files. On other data misa77's lead in decompression is up to 2.7 times,
  though its files are then larger. lz4 decompresses JSON 8% and logs 6% faster
  than pressa -1.
- **Size at level 1**: s2's files are 2% to 8% smaller on Silesia, source code
  and JSON. Outside JSON it decompresses at about half the speed.
- **Level 9 pays for its size**: it decompresses at 0.4 to 0.6 times the speed
  of zstd -22, whose files are 5% to 34% larger. It also takes the most memory:
  0.9 GB to compress, and up to 1.0 GB for programs. xz -6 compresses JSON 1.2
  times as fast, to files that are 8% larger.
- **Small files**: brotli knows common words in advance. On pieces of 16 KiB its
  files at -11 are 8% to 15% smaller than those of pressa -9, and on 128 KiB of
  English text 8%. On such pieces of English text xz -9 is up to 2% smaller too,
  and up to 64 KiB zstd -19 up to 3%. On JSON and source code of 2 to 16 KB
  zstd -3 makes files that are 1% to 2% smaller than those of pressa -3, and
  compresses in a fifth to a quarter less time.
- **Single files**: nine of the twelve files in Silesia come out smaller with
  pressa -9 than with either xz -9 or brotli -11. Of the others, xz's is 1.3%
  smaller for the star catalogue (`sao`) and brotli's for `xml`, and a novel
  (`dickens`) is a draw.
- **Plain text and some tables**: bzip3 makes the smallest files. On Silesia
  they are 1% smaller than those of pressa -9, and on everything but the program
  2% to 3% smaller than those of pressa -10. On JSON it also compresses twice as
  fast as pressa -10; elsewhere it is slower.
- **Level 10**: it decompresses at about 30 MB/s, a sixth to a quarter of xz's
  speed, and on programs, source code and logs its files are 4% to 14% larger
  than those of xz -9. Use it for text.

### Why not 20 times better

No general-purpose lossless compressor can be 20 times better than these on
such data, on any of the three measures:

- **Decompression.** Copying memory, with no decompression at all, runs at 7
  GB/s on this machine. That is 2.2 times lz4's speed and 5 times zstd's.
- **Compression.** 20 times zstd -1 would be 10 GB/s, faster than reading the
  input and writing it somewhere else.
- **Size.** 20 times smaller than zstd -19 would be 1.2% of the input. Even the
  strongest compressors there are (zpaq, paq8, cmix), which are far slower, stay
  above 10% on Silesia. No known method gets near 1.2%.

Such factors exist only where a general compressor misses what the data is:
[`pressa-screen`](screen/) sends 34 times fewer bytes than zstd -3 for shared
screens.

## Development

```sh
cargo test
cargo +nightly fuzz run decompress     # needs cargo-fuzz, run from fuzz/
cargo run --release --example pressabench -- -levels 1,3,5 /path/to/silesia.tar
```

To release a crate, set `version` in its `Cargo.toml`, merge to `main`, then push
a matching tag. The `release` workflow tests that commit and publishes the crate
to crates.io:

```sh
git tag v0.1.0 && git push origin v0.1.0                              # pressa
git tag pressa-screen-v0.1.0 && git push origin pressa-screen-v0.1.0  # pressa-screen
```

## License

Apache-2.0. See [LICENSE](LICENSE).
