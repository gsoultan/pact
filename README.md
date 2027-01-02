# pressa

pressa is a lossless compression library and command-line tool written in Rust.
Its goal is to beat today's best general-purpose codecs on the ratio and
speed trade-off, while keeping CPU and memory low. It is also meant to serve
real-time uses, such as screen sharing in Argus.

**Status: 0.1.0, format version 3.** The format can still change before 1.0, and
a new version may not read files made by an older one. Keep the originals, or
the version that made the files. The numbers below are honest, including the
ones pressa loses.

Measured with one thread on five sets of data: the Silesia corpus, a program,
source code, JSON and logs:

- **pressa -1 against lz4**: files are 2% to 13% smaller. It compresses 1.3 to
  1.4 times as fast and decompresses 1.1 to 1.6 times as fast.
- **pressa -2 against zstd -1**: files are 0.8% to 2% smaller. It compresses 1.3
  to 1.5 times as fast and decompresses 1.4 to 2 times as fast.
- **pressa -3**, the default, **against zstd -3**: files are 0.5% to 21%
  smaller. It compresses 1.1 to 1.35 times as fast and decompresses 1.4 to 1.9
  times as fast.
- **pressa -9 against brotli -11** with its largest window: files are 0.2% to
  20% smaller. It compresses 4 to 14 times as fast and decompresses 1.4 to 2.2
  times as fast.
- **pressa -9 against xz -9**: files are 0.9% to 13% smaller. It decompresses 4
  to 7 times as fast. It compresses 1 to 2.7 times as fast, except on JSON,
  where xz is 1.5 times as fast.
- **pressa -10** makes files that are 8% to 14% smaller than those of xz -9 on
  Silesia, programs, JSON and logs, and 2% smaller on source code.

It does not win everywhere. See [Where pressa loses](#where-pressa-loses).

## Use

### Library

pressa needs Rust 1.88 or newer.

```toml
[dependencies]
pressa = "0.1"
# or the newest code:
# pressa = { git = "https://github.com/gsoultan/pressa" }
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
let mut out = vec![0; pressa::content_size(&frame)? as usize];
let n = d.decompress_to_slice(&frame, &mut out)?;
```

`decompress` refuses to produce more than 1 GiB, so a small hostile frame cannot
take all the memory. Set `max_output` in `Options` to change that. `Options` also has
`threads`, `checksum` and `block_log`, which sets the block size.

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

### Command line

```sh
cargo install pressa      # or: cargo install --git https://github.com/gsoultan/pressa pressa
pressa -l 3 file          # writes file.pressa
pressa -d file.pressa     # writes file
tar c dir | pressa - | ssh host 'pressa -d - | tar x'   # streams, like gzip
```

| Option | Meaning |
|---|---|
| `-l level` | 1 to 10; 3 if not given |
| `-d` | decompress |
| `-T threads` | threads to use; all cores if not given. Streams always use one |
| `-o out` | the file to write |
| `-` as the file | read standard input, and write standard output unless `-o` is given |

pressa keeps the input file, and replaces the output file if there is one. It has
no limit of 1 GiB.

### Older files

This version reads only format version 3. Files that begin with
`PACT` are older, from when the project was called pact or shortly after, and
need the version that made them.

### Levels

Levels 1 (fastest) to 8 decompress at 1.3 to 7.5 GB/s per core. Level 9 is for
files that are kept, and decompresses at 0.5 to 1.7 GB/s. Level 10 makes the
smallest files. It samples the data first, and codes each part with the engine
that suits it: level 9's, or one that sorts the text. Sorted parts are mostly
plain text and decompress at only about 20 MB/s, the others about as fast as at
level 9. Levels 3 to 10 also recognize programs and filter them first.

Blocks are independent, so the one-off functions use every core. They are 4 MiB
at levels 1 to 4, 8 MiB at 5, 16 MiB at 6 and 7, and up to 64 MiB from 8 on,
unless `block_log` says otherwise. Each block carries a CRC-32C unless turned
off. The frame header stores the content size, so a reader can size its buffer
exactly. A streamed frame only does so if the sender gave the size with
`pledged_size`.

**Memory.** A context keeps its memory between calls, and a warm one allocates
nothing in either direction; a test with a counting allocator checks that at
every level. Levels 8 to 10 sort suffixes, which takes working memory that
depends on the data, so those compressors are warm once they have seen similar
data; the others are warm after one full block. So is the memory for programs,
which is only taken when one comes by. This is what a context holds, with what
it holds after a program in brackets:

| Level | Compressing | 64 KiB blocks, after a program | Decompressing |
|---|---:|---:|---:|
| 1 | 0.1 MB | 0.1 MB | 0.1 MB |
| 2 | 0.5 MB | 0.5 MB | 0.1 MB |
| 3 | 1.3 MB (8 MB) | 1.4 MB | 0.1 MB (3 MB) |
| 4 | 1.9 MB (8 MB) | 1.3 MB | 0.1 MB (3 MB) |
| 5 | 5.1 MB (18 MB) | 1.3 MB | 0.1 MB (6 MB) |
| 6 | 5.2 MB (30 MB) | 1.3 MB | 0.1 MB (13 MB) |
| 7 | 18 MB (43 MB) | 1.3 MB | 0.1 MB (13 MB) |
| 8 | 82 MB (212 MB) | 8 MB | 0.1 MB (51 MB) |
| 9 | 276 MB (503 MB) | 40 MB | 1.5 MB (52 MB) |
| 10 | 382 MB (687 MB) | 44 MB | 88 MB (168 MB) |

While it works, level 9 can take up to 70 MB more than it keeps. For comparison,
zstd holds 0.6 MB to compress at level 1, 1.3 MB at 3, 11 MB at 9, 85 MB at 19
and 740 MB at 22. lz4 needs only 16 KB.

That is all on top of the input and output, which the caller owns; the streaming
types also hold one block of each. From level 4 on, smaller blocks take less.

**Safety.** The hot loops of the LZ engine, of levels 9 and 10 and of the filter
for programs use `unsafe` for unaligned loads and stores without bounds checks, and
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
  copies. Level 1 (`src/near.rs`, `src/neardec.rs`) has a layout of its own,
  which the decoder reads where it is, without buffers.
- **Finding matches** (`src/near.rs`, `src/fast.rs`, `src/parse.rs`,
  `src/rows.rs`, `src/suffix.rs`, `src/optimal.rs`):

  | Level | Method | Table |
  |---|---|---:|
  | 1 | an encoder of its own: one candidate per position, offsets under 64 KiB, the last offset tried at 29 positions at once, nothing entropy coded | 32 KB |
  | 2 | one candidate per position, and the next position's too before a match is taken | 64 KB |
  | 3 | a long and a short candidate per position, and one more look a byte further on after a long match | 640 KB |
  | 4 to 7 | rows of 4, 8, 16 and 32 recent positions with the same hash, compared at once by a tag kept beside each | 1, 4, 4 and 16 MB |
  | 8 | a suffix array over a window of 6 MiB that moves along gives the nearest match of every length, a table of hashes some that are further back, and a price-based search in two passes picks the cheapest path, with the two best ways to each position kept | 80 MB |
  | 9 | the same with a window of 24 MiB and matches from two bytes on; each part is searched twice, and the second time the four best ways to each position are kept | 270 MB |

- **Level 9** (`src/deep.rs`, `src/deepparse.rs`, `src/deepenc.rs`,
  `src/deepdec.rs`) finds matches like level 8, from two bytes on, and codes
  them with a model that learns as it goes. Every command, length byte, offset
  symbol and literal is two symbols of four bits, each predicted by the average
  of two adaptive frequency rows picked by what came before, and written with
  rANS. Literals in long runs gain the least from that and take the longest, so
  they stay Huffman coded, and so does any other stream that would gain little.
  Three of the four streams are coded in four lanes, which lets the decoder work
  on several symbols at a time. A block does not start from nothing: the rows
  start from statistics that are typical, or for literals, from some that the
  block brings. Blocks of up to 128 KiB use level 8's coder where that is about
  as small.
- **Filter for programs** (`src/filter.rs`), levels 3 to 10: finds x86 and
  ARM64 code and the tables of addresses beside it in each block. It turns the
  distances in calls and loads into addresses, and moves the operands of x86
  code into streams of their own. Decoding undoes it from the instructions
  themselves. It makes the Chromium binary about 15% smaller.
- **Level 10** (`src/best.rs`, `src/lzp.rs`, `src/bwt.rs`, `src/cm.rs`) codes an
  eighth of each MiB with both level 5 and the sort. Where the sort is clearly
  better it does that part alone, in blocks of up to 16 MiB. The other parts go
  to level 9's coder, and to both if they are not programs, and the smaller
  result is kept. So a block ends about where the kind of data changes. Before a
  block is sorted, long repeats are taken out. They are found by the four bytes
  before them, so they need no distances, and on JSON that leaves a tenth of the
  work. The rest is sorted with the Burrows-Wheeler transform. The sort puts a
  third of the suffixes in order by comparing eight bytes at a time, then places
  the rest from those in two sweeps that fetch text ahead of use (SA-IS);
  repeats too long for that are sorted as a smaller string, so the time stays in
  proportion on any input. Sorted text is mostly runs, so it is coded a run at a
  time: the byte as eight yes/no answers and the length as a few more. Each
  answer is predicted by a fast and a slow counter in each of four contexts, a
  small logistic mixer learns which to trust, and an arithmetic coder writes the
  result. bzip3 asks eight questions for every byte of the sorted text. The
  decoder undoes the transform in eight interleaved walks, two bytes per memory
  lookup.
- **Entropy** (`src/huff.rs`): canonical Huffman with codes of at most 11 bits
  for all four streams of levels 2 to 8, each cut into eight interleaved parts
  (two if it is short), so the decoder has eight symbols in flight, and takes
  two per lookup when codes are short. Literals may have up to four codes,
  picked by the byte before. With AVX2 the encoder writes all eight at once.
  Level 2 fits the codes of long streams to a sample, which makes its output
  0.13% larger on Silesia. Asymmetric numeral systems in place of Huffman would
  save under 1% of the output there, and would cost speed.

Planned next:

1. A sliding window across blocks for levels 1 to 5.

## Benchmark

One thread on an Intel Xeon at 2.30 GHz with 4 cores, one program at a time. The
rivals are C or C++ builds measured with lzbench, except s2, which is Go with
assembly and ran in a small program of its own. pressa is measured with
`pressabench`, in the same way: buffers and contexts are made before the clock
starts, and checksums are off, as they are for the rivals. Speeds are MB/s of
input. All results are in [bench/results.csv](bench/results.csv), with the
number of rounds behind each. Programs took turns, and the figures are medians
over the rounds. The fast levels had eight rounds, zstd -12 and -19, xz and
pressa -8 to -10 had three, and the slowest rivals one. This machine has times
when all of it runs up to 30% slower, so differences in speed under 10% say
little.

### Silesia

The [Silesia corpus](https://sun.aei.polsl.pl/~sdeor/index.php?page=silesia) as
one tar, 211,957,760 bytes.

| Codec | Ratio (% of input) | Compress MB/s | Decompress MB/s |
|---|---:|---:|---:|
| lz4 1.12.0 --fast -3 | 50.08 | 723 | 3178 |
| snappy 1.3.1 | 47.86 | 624 | 1265 |
| lz4 1.12.0 | 47.32 | 634 | 2997 |
| misa77 0.9.0 -1 | 46.74 | 398 | 4196 |
| **pressa -1** | 46.45 | 890 | 4797 |
| zxc 1.1.0 -3 | 46.40 | 283 | 3602 |
| s2 1.21.0 fast | 45.89 | 642 | 1628 |
| s2 1.21.0 better | 40.65 | 303 | 1318 |
| misa77 0.9.0 -4 | 40.33 | 54 | 4343 |
| lzav 7.2 -1 | 39.23 | 438 | 1920 |
| s2 1.21.0 best | 36.88 | 14.4 | 1272 |
| lz4hc 1.12.0 -9 | 36.75 | 40 | 3094 |
| zstd 1.6.0 -1 | 34.53 | 509 | 1392 |
| **pressa -2** | 34.24 | 686 | 2256 |
| libdeflate 1.27 -6 | 31.85 | 125 | 1035 |
| zstd 1.6.0 -3 | 31.20 | 254 | 1201 |
| **pressa -3** | 30.61 | 298 | 1825 |
| zstd 1.6.0 -5 | 29.60 | 128 | 1135 |
| **pressa -4** | 28.75 | 135 | 1738 |
| zstd 1.6.0 -7 | 28.43 | 78 | 1157 |
| brotli 1.2.1 -5 | 28.10 | 45 | 438 |
| zstd 1.6.0 -9 | 27.87 | 58 | 975 |
| **pressa -5** | 27.66 | 86 | 1612 |
| misa77ec 0.9.0 -11 | 27.40 | 36 | 1836 |
| zstd 1.6.0 -12 | 27.32 | 23 | 868 |
| **pressa -6** | 27.14 | 73 | 1438 |
| zstd 1.6.0 -15 | 26.83 | 3.3 | 641 |
| **pressa -7** | 26.70 | 44 | 1312 |
| zstd 1.6.0 -17 | 25.58 | 2.1 | 531 |
| zstd 1.6.0 -19 | 24.93 | 1.7 | 811 |
| zstd 1.6.0 -22 | 24.67 | 1.1 | 829 |
| **pressa -8** | 24.09 | 2.3 | 1257 |
| brotli 1.2.1 -11 | 23.82 | 0.5 | 394 |
| brotli 1.2.1 -d24 -11 | 23.48 | 0.5 | 240 |
| xz 5.8.5 -6 | 23.35 | 2.0 | 117 |
| xz 5.8.5 -9 | 23.01 | 1.6 | 112 |
| fastlzma2 1.0.1 -10 | 22.96 | 2.5 | 87 |
| lzlib 1.16 -9 | 22.79 | 1.2 | 67 |
| **pressa -9** | 22.58 | 2.5 | 516 |
| kanzi 2.6.0 -7 | 22.32 | 11.8 | 15.8 |
| bzip3 1.5.5 -5 | 22.29 | 10.2 | 9.3 |
| **pressa -10** | 20.58 | 3.4 | 26 |
| kanzi 2.6.0 -8 | 20.41 | 2.5 | 2.7 |
| kanzi 2.6.0 -9 | 19.75 | 2.0 | 1.9 |

### Other data

Each cell compares pressa with the rival on that data: size, compression speed,
decompression speed. Below 0% and above 1x are in pressa's favour. The data are
the first 50 MB each of a Chromium binary, the Go source tree and a tar of npm
registry documents (JSON), and 4.5 MB of system and server logs from Loghub.

| | Silesia | Chromium binary | source code | JSON | logs |
|---|---|---|---|---|---|
| pressa -1 against lz4 | -1.8%, 1.40x, 1.60x | -13.3%, 1.33x, 1.40x | -2.4%, 1.35x, 1.47x | -8.8%, 1.34x, 1.14x | -5.8%, 1.29x, 1.28x |
| pressa -2 against zstd -1 | -0.8%, 1.35x, 1.62x | -1.8%, 1.47x, 1.54x | -1.4%, 1.30x, 1.54x | -1.1%, 1.46x, 1.42x | -1.8%, 1.32x, 1.95x |
| pressa -3 against zstd -3 | -1.9%, 1.17x, 1.52x | -20.8%, 1.27x, 1.50x | -0.5%, 1.17x, 1.66x | -1.4%, 1.35x, 1.37x | -4.1%, 1.10x, 1.89x |
| pressa -4 against zstd -5 | -2.9%, 1.05x, 1.53x | -22.6%, 1.24x, 1.42x | -1.2%, 1.07x, 1.70x | -2.7%, 1.28x, 1.45x | -7.5%, 1.10x, 1.90x |
| pressa -5 against zstd -7 | -2.7%, 1.10x, 1.39x | -20.6%, 1.35x, 1.43x | -0.4%, 1.12x, 1.53x | -2.5%, 0.91x, 1.05x | -7.0%, 1.12x, 1.79x |
| pressa -6 against zstd -9 | -2.6%, 1.26x, 1.48x | -20.5%, 1.80x, 1.37x | -0.3%, 1.35x, 1.40x | -2.6%, 1.12x, 1.21x | -5.1%, 1.46x, 1.51x |
| pressa -7 against zstd -12 | -2.3%, 1.93x, 1.51x | -21.2%, 3.51x, 1.46x | -0.1%, 1.64x, 1.35x | -2.6%, 1.92x, 1.48x | -4.7%, 1.80x, 1.40x |
| pressa -8 against zstd -19 | -3.4%, 1.38x, 1.55x | -20.9%, 2.31x, 1.29x | -0.3%, 1.29x, 1.51x | -4.2%, 1.31x, 1.31x | -2.5%, 1.54x, 1.54x |
| pressa -9 against zstd -22 | -8.5%, 2.28x, 0.62x | -25.0%, 3.90x, 0.76x | -2.9%, 2.49x, 0.83x | -6.8%, 4.78x, 0.63x | -12.6%, 2.84x, 0.52x |
| pressa -9 against brotli -d24 -11 | -3.8%, 5.10x, 2.15x | -19.8%, 13.75x, 1.92x | -0.2%, 5.16x, 1.88x | -1.3%, 3.95x, 2.09x | -6.0%, 8.73x, 1.41x |
| pressa -9 against xz -9 | -1.9%, 1.58x, 4.60x | -13.0%, 2.72x, 4.86x | -0.9%, 1.36x, 4.18x | -6.9%, 0.66x, 6.69x | -10.7%, 1.04x, 4.07x |
| pressa -10 against lzlib -9 | -9.7%, 2.77x, 0.38x | -13.7%, 4.43x, 6.20x | +0.2%, 1.76x, 6.13x | -5.4%, 2.44x, 8.06x | -5.5%, 2.38x, 5.73x |
| pressa -10 against kanzi -8 | +0.8%, 1.36x, 9.62x | -15.9%, 1.29x, 154.37x | +21.9%, 0.64x, 203.90x | +2.4%, 1.29x, 276.42x | +15.8%, 0.92x, 174.88x |
| pressa -10 against bzip3 -5 | -7.7%, 0.34x, 2.76x | -39.9%, 0.41x, 48.17x | -3.9%, 0.19x, 46.61x | -1.7%, 0.13x, 28.64x | -20.0%, 0.21x, 29.43x |

Levels 1 to 8 make smaller files than their zstd or lz4 rival in all 40
comparisons, decompress faster in all 40 and compress faster in 39. Only zstd -7
is faster, on JSON, and there pressa -4 beats it on all three counts. brotli has
the two windows lzbench offers, 4 MiB and 16 MiB (-d24).

The file with all results has 170 pairs of a rival's setting and a set of data.
In 128 of them some level of pressa is at least as good on size and on both
speeds at once. In none does a rival beat a level of pressa on all three.

Random bytes and already compressed files grow by 0.01% at most. pressa passes
random bytes on at 1.1 to 3.3 GB/s at levels 1 to 7. zstd does 0.8 to 3.5 GB/s up
to level 12, lz4 5.6 and s2 at its fastest 5.9.

### Where pressa loses

- **Size at any price**: kanzi -8 and -9 and other slow programs that mix many
  models make smaller files. kanzi -9 is 4% smaller than pressa -10 on Silesia,
  3% on JSON, 16% on logs and 21% on source code. On the program it is 13%
  larger. It compresses and decompresses at 2 to 4 MB/s, so reading such a file
  takes about as long as making it.
- **Level 10 takes long**: bzip3 -5 compresses 2.5 to 7.5 times as fast and kanzi
  -7 2.7 to 11 times, to files that are 2% to 67% larger. Where most of the data
  is plain text, as in Silesia, level 10 decompresses at 26 MB/s, a quarter of
  xz's speed.
- **Level 9 pays for its size**: it decompresses at 0.5 to 0.8 times the speed
  of zstd -22, whose files are 3% to 33% larger. xz -9 compresses JSON 1.5 times
  as fast, to files that are 7% larger.
- **Source code**: lzlib -9 makes files that are 0.2% smaller than those of
  pressa -10, and zstd -22 files that are 1.5% smaller than those of pressa -8.
- **Decompression at any price**: misa77 is made for that. On logs its level 1
  decompresses 1.9 times as fast as pressa -1, with files that are 26% larger.
  Its level 4 is about as fast as pressa -1 on Silesia, source code and the
  program and makes smaller files on the first two, but compresses at 50 to 100
  MB/s. misa77ec -11 decompresses 1.4 to 1.5 times as fast as pressa -7 on all
  but JSON, for 3% to 23% larger files.
- **Level 1 on JSON**: s2 compresses about as fast to files that are 6%
  smaller, but decompresses at 0.8 times the speed.
- **Small messages**: where each piece of 4 KB is compressed on its own, zstd's
  files are up to 5% smaller than those of the same levels of pressa, and up to
  3% at 16 KB. From 64 KB on they are about the same or larger. On such pieces
  zstd -3 also compresses up to 1.6 times as fast as pressa -3. lz4's are up to
  5% smaller at 4 KB for English text and JSON. brotli knows common words in
  advance: at -11 its files are 12% to 20% smaller than those of pressa -9 at 4
  KB, 8% to 15% at 16 KB, and up to 10% at 64 KB.
- **Single files**: taken one by one, all twelve files in Silesia come out
  smaller with pressa -10 than with zstd -22 and brotli -11, and eleven than with
  xz -9. The twelfth, a star catalogue (`sao`), is a draw. bzip3 makes smaller
  files of `dickens` (1.5%), `webster`, `mr` and `reymont` (under 1%).
- **Memory**: lz4 needs 16 KB to compress, pressa -1 120 KB. Programs take more
  than other data at every level from 3 on, because of their filter.

### Why not 20 times better

No general-purpose lossless compressor can be 20 times better than these on
such data, on any of the three measures:

- **Decompression.** Copying memory, with no decompression at all, runs at 6.3
  GB/s on this machine. That is 2.1 times lz4's speed, 4.5 times zstd's and 1.3
  times that of pressa -1.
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
cargo test --workspace                 # pressa and pressa-screen
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings
cargo +nightly fuzz run decompress     # needs cargo-fuzz, run from fuzz/
cargo run --release --example pressabench -- -levels 1,3,5 /path/to/silesia.tar
```

To release a crate, set `version` in its `Cargo.toml`, merge to `main`, then push
a matching tag. The `release` workflow tests that commit and publishes the crate
to crates.io. It needs a crates.io token in the repository secret
`CARGO_REGISTRY_TOKEN`:

```sh
git tag v0.1.0 && git push origin v0.1.0                              # pressa
git tag pressa-screen-v0.1.0 && git push origin pressa-screen-v0.1.0  # pressa-screen
```

## License

Apache-2.0. See [LICENSE](LICENSE).
