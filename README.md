# pressa

pressa is a lossless compression library and command-line tool written in Rust.
Its goal is to beat today's best general-purpose codecs on the ratio and
speed trade-off, while keeping CPU and memory low. It is also meant to serve
real-time uses, such as screen sharing in Argus.

**Status: 0.2.0, format version 3.** The format can still change before 1.0, and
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

- **Messages of 4 to 16 KB**, each compressed on its own: pressa -2 to -9 make files
  that are 1% to 6% smaller than those of zstd at the matching level. pressa -10
  makes files that are 2% to 11% smaller than those of brotli -11 and compresses 1.2
  to 2.2 times as fast, but decompresses at only 3 to 6 MB/s.
- **Messages on one connection** that can refer to those before: 1.2 to 4 times
  smaller than each on its own. For 4 KB and 4 MiB to refer to, pressa -2 to -7 are
  0.8% to 13% smaller than zstd at the matching level, and pressa -10 is 7% to 23%
  smaller than brotli -11. They all decompress more slowly than their rivals.
- **Updates of a file**, for who has the version before: on five pairs of versions,
  pressa -3 makes smaller patches than bsdiff and zstd -3, and pressa -10 the smallest
  of all, 3% to 75% below the best of zstd, xdelta3, bsdiff and HDiffPatch.
- **Logs**, with the option `--logs`: pressa -3 makes files that are 37% to 65% smaller
  than those of zstd -3, and 7% to 34% smaller than those of brotli -11, which takes
  over 200 times as long. It compresses at 0.3 to 0.6 times the speed of zstd -3 and
  decompresses at a fifth to a third of it.

It does not win everywhere. See [Where pressa loses](#where-pressa-loses).

## Use

### Library

pressa needs Rust 1.88 or newer.

```toml
[dependencies]
pressa = "0.2"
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

Messages on one connection are much alike. With `history`, each can refer to those
before it, and the codes fit what has been sent so far:

```rust
let mut enc = pressa::stream::Encoder::new(socket, 3).history(18); // 256 KiB
```

Both sides then remember the last 64 KiB, 256 KiB, 1 MiB or 4 MiB (16, 18, 20 or 22),
and up to half as much again. A receiver refuses more than its `max_block_log`. All
messages have to arrive, in order, and a frame made this way is decoded on one thread.
[Messages on one connection](#messages-on-one-connection) has the sizes.

Logs have an entry on each line, and the lines are much alike. An option splits them into
columns, which makes them 34% to 63% smaller at the default level:

```rust
let options = pressa::Options { logs: true, ..Default::default() };
let frame = pressa::compress(&log, &options);
```

[Logs](#logs) has the numbers. `Compressor` and `stream::Encoder` have `logs(true)` for it.
Decompressing takes no option. It is off unless asked for, because it is slower both ways.
Data that is not like that is compressed as usual.

When the other side has an older version of a file, send only what changed:

```rust
let patch = pressa::patch::make(&old, &new, 9);
let new = pressa::patch::apply(&old, &patch)?;
```

It takes exactly the same old version to get the new one back, so keep that as long as
the patch. A patch knows how long it was, and has a checksum of the new one, so a wrong
one gives an error and no wrong file. `patch::Encoder` and `patch::Decoder` keep
their memory for the next one. [New versions of a file](#new-versions-of-a-file) has the
sizes.

### Command line

```sh
cargo install pressa      # or: cargo install --git https://github.com/gsoultan/pressa pressa
pressa -l 3 file          # writes file.pressa
pressa -d file.pressa     # writes file
tar c dir | pressa - | ssh host 'pressa -d - | tar x'   # streams, like gzip
pressa --logs app.log           # for logs, about half the size
pressa --from v1 v2             # writes v2.pressa, with only what changed since v1
pressa -d --from v1 v2.pressa   # writes v2
```

| Option | Meaning |
|---|---|
| `-l level` | 1 to 10; 3 if not given |
| `-d` | decompress |
| `-T threads` | threads to use; all cores if not given. Streams always use one |
| `--logs` | split lines into columns, which suits [logs](#logs). `-d` does not need it |
| `--from old` | store only what changed since this version, or get it back with that |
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
level 9. Blocks of up to 64 KiB mostly get a third engine, which decompresses at
only 3 to 5 MB/s: a message of 4 KB takes a bit over a millisecond. Levels 3 to 10 also recognize programs and filter them first.

Blocks are independent, so the one-off functions use every core. They are 4 MiB
at levels 1 to 4, 8 MiB at 5, 16 MiB at 6 and 7, and up to 64 MiB from 8 on,
unless `block_log` says otherwise. With `logs` they are 32 MiB. Each block carries a CRC-32C unless turned
off. The frame header stores the content size, so a reader can size its buffer
exactly. A streamed frame only does so if the sender gave the size with
`pledged_size`.

**Memory.** A context keeps its memory between calls, and a warm one allocates
nothing in either direction; a test with a counting allocator checks that at
every level. Levels 8 to 10 sort suffixes, which takes working memory that
depends on the data, so those compressors are warm once they have seen similar
data; the others are warm after one full block. Two kinds of memory are only taken
when they are first needed: for programs, and at levels 2 to 10 for blocks of up to
64 KiB, which is up to 1 MB and at level 10 about 5 MB in each direction. This is what a context holds, with what
it holds after a program in brackets:

| Level | Compressing | 64 KiB blocks, after a program | Decompressing |
|---|---:|---:|---:|
| 1 | 0.1 MB | 0.1 MB | 0.1 MB |
| 2 | 0.5 MB | 0.7 MB | 0.1 MB |
| 3 | 1.3 MB (8 MB) | 1.4 MB | 0.1 MB (3 MB) |
| 4 | 1.9 MB (8 MB) | 1.5 MB | 0.1 MB (3 MB) |
| 5 | 5.1 MB (18 MB) | 1.5 MB | 0.1 MB (6 MB) |
| 6 | 5.2 MB (30 MB) | 1.5 MB | 0.1 MB (13 MB) |
| 7 | 18 MB (43 MB) | 1.5 MB | 0.1 MB (13 MB) |
| 8 | 82 MB (212 MB) | 8 MB | 0.1 MB (51 MB) |
| 9 | 276 MB (503 MB) | 40 MB | 1.5 MB (52 MB) |
| 10 | 382 MB (687 MB) | 52 MB | 88 MB (168 MB) |

While it works, level 9 can take up to 70 MB more than it keeps. For comparison,
zstd holds 0.6 MB to compress at level 1, 1.3 MB at 3, 11 MB at 9, 85 MB at 19
and 740 MB at 22. lz4 needs only 16 KB.

Splitting logs into columns takes memory of its own, which depends on the data. With three
logs of 32 MB, a compressor held 56 to 74 MB at levels 1 to 7, 175 MB at 9 and 202 MB at
10, and a decompressor 28 to 42 MB. With blocks of 4 MiB it was 12 to 21 MB, 82 MB and 99
MB, and 8 to 17 MB.

That is all on top of the input and output, which the caller owns; the streaming
types also hold one block of each. From level 4 on, smaller blocks take less.

**Safety.** The hot loops of the LZ engine, of levels 9 and 10, of the filter
for programs and of the columns for logs use `unsafe` for unaligned loads and stores without bounds checks, and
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
- **Dictionary** (`src/dict.rs`, `src/dict.bin`), levels 2 to 10: a message of a
  few KB has little to refer back to. So blocks of up to 64 KiB are coded as if
  32 KiB of common text stood in front of them: words, and phrases from source
  code, JSON, HTML, HTTP and logs. They were taken from open source packages, and
  only if several unrelated ones had them. Huffman codes that fit such blocks are
  built in too, so that a small one need not bring its own. Level 1 does without
  the dictionary, to stay as fast as it is.
- **Messages on one connection** (`src/linked.rs`, `src/learnt.rs`, `src/tree.rs`):
  with `history`, the tables of matches are kept from block to block, and so are the
  counts of all symbols. Both sides make new Huffman codes from those counts when they
  have changed by a quarter, so no block has to bring a code. There are four for
  literals, picked by what kind of byte is before. Level 8 finds matches with binary
  trees, which cost the same however short a block is, and level 9 is the same as 8.
  Level 10 keeps the model of `src/mix.rs` for as long as the frame goes on. Level 1
  remembers 64 KiB at most.
- **Patches** (`src/patch.rs`, `src/versions.rs`, `src/moved.rs`): parts of the new
  version that are nearly the same in the old one become copies, and the few bytes in them
  that differ are written down apart. They are found with a table of every 16th place in
  the old version, or every 32nd in text, and a small one of what is near. When a program
  grows somewhere, all that follows moves, and every address of it changes: from level 2
  on, both sides predict how, from the addresses before, so only surprises take room. Bytes
  that are really new are coded after the part of the old version that they replace.
- **Logs** (`src/columns.rs`): a line is a template with variables in it, which are the
  runs of letters and digits that have a digit. Lines with the same template are put
  together, and what was at the same place in each. Most variables are what was there the
  last time, or what came after the same variables before, and take a code of one byte
  that compresses to almost nothing. Most numbers are written as how far they are from one
  before, UUIDs and other hexadecimal digits with four bits each, and words that came up
  before as a number. Each of those is a stream of its own, which the level's coder then
  compresses.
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
- **Small blocks at level 10** (`src/mix.rs`): up to 64 KiB, it also tries a coder
  that predicts each half of a byte from eight contexts at once: the last one, two,
  three, four and six bytes, the word so far, and what followed the last time the
  same five bytes came by. Weights that it learns mix what they say, and it has
  been through the dictionary before the block begins. Undoing that takes as long
  as doing it.
- **Entropy** (`src/huff.rs`): canonical Huffman with codes of at most 11 bits
  for all four streams of levels 2 to 8, each cut into eight interleaved parts
  (two if it is short), so the decoder has eight symbols in flight, and takes
  two per lookup when codes are short. Literals may have up to four codes,
  picked by the byte before. With AVX2 the encoder writes all eight at once.
  Level 2 fits the codes of long streams to a sample, which makes its output
  0.13% larger on Silesia. Asymmetric numeral systems in place of Huffman would
  save under 1% of the output there, and would cost speed.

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

### Small messages

The same comparison where each piece of 4 KB is compressed on its own, for the first
4 MiB of Silesia (a novel, and so English text), of the source code, of the JSON and
of the logs:

| | English text | source code | JSON | logs |
|---|---|---|---|---|
| pressa -1 against lz4 | +5.5%, 1.42x, 1.20x | -7.3%, 1.22x, 1.03x | +2.5%, 1.21x, 0.91x | -3.9%, 1.13x, 0.94x |
| pressa -2 against zstd -1 | -2.5%, 0.91x, 0.95x | -1.8%, 1.16x, 1.11x | -4.0%, 1.10x, 0.94x | -3.0%, 1.29x, 1.17x |
| pressa -3 against zstd -3 | -3.7%, 0.75x, 0.86x | -2.5%, 0.79x, 1.01x | -2.8%, 0.87x, 1.04x | -4.9%, 0.77x, 1.03x |
| pressa -4 against zstd -5 | -4.7%, 1.12x, 0.82x | -2.5%, 0.92x, 0.96x | -3.6%, 1.34x, 0.97x | -4.8%, 0.93x, 0.89x |
| pressa -5 against zstd -7 | -5.2%, 1.10x, 0.96x | -2.7%, 1.11x, 0.96x | -3.8%, 1.39x, 0.97x | -5.0%, 1.01x, 0.89x |
| pressa -6 against zstd -9 | -5.4%, 1.46x, 0.91x | -2.9%, 2.01x, 0.94x | -3.8%, 1.79x, 0.99x | -5.2%, 1.55x, 0.87x |
| pressa -8 against zstd -19 | -6.4%, 0.43x, 0.70x | -2.6%, 0.97x, 1.05x | -4.9%, 0.54x, 0.80x | -5.4%, 1.21x, 0.89x |
| pressa -9 against zstd -22 | -6.4%, 0.45x, 0.79x | -2.6%, 0.72x, 1.01x | -4.9%, 0.59x, 0.80x | -5.4%, 1.12x, 0.83x |
| pressa -10 against brotli -11 | -9.4%, 1.56x, 0.03x | -5.0%, 1.64x, 0.02x | -10.9%, 1.78x, 0.03x | -2.8%, 2.17x, 0.02x |

And for pieces of 16 KB:

| | English text | source code | JSON | logs |
|---|---|---|---|---|
| pressa -1 against lz4 | +0.6%, 1.32x, 1.19x | -10.9%, 1.24x, 1.21x | -1.0%, 1.07x, 0.95x | -6.1%, 1.27x, 1.12x |
| pressa -2 against zstd -1 | -1.2%, 1.11x, 1.08x | -2.6%, 1.27x, 1.29x | -2.9%, 1.18x, 1.05x | -2.4%, 1.19x, 1.23x |
| pressa -3 against zstd -3 | -2.3%, 0.98x, 1.25x | -1.9%, 0.86x, 1.06x | -1.9%, 0.88x, 0.98x | -3.8%, 0.85x, 1.12x |
| pressa -4 against zstd -5 | -2.3%, 1.30x, 1.10x | -1.5%, 1.04x, 1.07x | -2.4%, 1.34x, 1.05x | -3.3%, 1.08x, 0.96x |
| pressa -5 against zstd -7 | -2.5%, 1.65x, 1.05x | -1.4%, 1.34x, 1.07x | -2.4%, 1.48x, 1.02x | -3.4%, 1.38x, 0.95x |
| pressa -6 against zstd -9 | -3.4%, 2.35x, 0.85x | -1.8%, 2.67x, 1.12x | -2.5%, 2.91x, 1.13x | -3.7%, 2.18x, 0.95x |
| pressa -8 against zstd -19 | -3.4%, 0.60x, 1.04x | -2.8%, 1.01x, 1.14x | -4.1%, 0.83x, 0.93x | -3.9%, 1.34x, 0.84x |
| pressa -9 against zstd -22 | -3.4%, 0.33x, 1.08x | -3.1%, 0.79x, 0.86x | -4.1%, 1.45x, 0.99x | -4.4%, 0.93x, 0.68x |
| pressa -10 against brotli -11 | -9.0%, 1.80x, 0.03x | -6.4%, 1.81x, 0.02x | -2.5%, 1.25x, 0.02x | -4.5%, 2.08x, 0.01x |

Levels 2 to 9 make smaller files than zstd in all of these, and level 10 smaller
ones than brotli -11, the strongest of the rivals here. What that costs in speed is
under [Where pressa loses](#where-pressa-loses). All levels, and pieces of 64 and 128
KB, are in [bench/small.csv](bench/small.csv). Speeds are the best of several rounds.

pressa and brotli have a dictionary built in. None of these files went into pressa's;
[docs/format.md](docs/format.md#dictionary) says what did. zstd and lz4 have none, but can use one
that is trained on messages like yours and sent to the receiver beforehand. That was
not measured. It should make smaller files than any of these where messages are
much alike. pressa has no such option.

### Messages on one connection

The same pieces of 4 KB once more, this time sent one after another on one connection
with [`history`](#library). Each can be unpacked as soon as it arrives. This is how
many times smaller they come out than when each stands on its own, over all levels:

| History | English text | source code | JSON | logs |
|---|---|---|---|---|
| 64 KiB | 1.2 to 1.4 times | 1.3 to 1.5 times | 3.5 to 4.1 times | 1.7 to 2.4 times |
| 4 MiB | 1.2 to 1.5 times | 1.3 to 1.5 times | 3.5 to 4.1 times | 1.7 to 2.5 times |

The rivals have modes like that too. Here are all of them with 4 MiB to refer to,
except lz4, which has no more than 64 KiB:

| | English text | source code | JSON | logs |
|---|---|---|---|---|
| pressa -1 against lz4 | -10.1%, 0.58x, 0.56x | -11.7%, 0.85x, 0.66x | -3.7%, 0.89x, 0.36x | -8.2%, 0.99x, 0.65x |
| pressa -2 against zstd -1 | -8.5%, 0.63x, 0.51x | -6.7%, 1.15x, 0.84x | -1.6%, 0.95x, 0.47x | -3.8%, 1.17x, 0.84x |
| pressa -3 against zstd -3 | -1.1%, 0.95x, 0.71x | -4.4%, 1.08x, 0.90x | -3.5%, 0.96x, 0.52x | -9.0%, 1.14x, 0.86x |
| pressa -4 against zstd -5 | -1.2%, 0.98x, 0.69x | -6.7%, 0.86x, 0.90x | -6.1%, 0.95x, 0.58x | -12.8%, 0.94x, 0.89x |
| pressa -5 against zstd -7 | -0.8%, 1.12x, 0.73x | -3.9%, 1.01x, 0.85x | -4.7%, 1.13x, 0.58x | -9.8%, 1.28x, 0.88x |
| pressa -6 against zstd -9 | -1.3%, 1.41x, 0.89x | -3.3%, 1.12x, 0.83x | -4.3%, 1.21x, 0.59x | -6.5%, 1.40x, 0.88x |
| pressa -8 against zstd -19 | +0.2%, 0.89x, 0.90x | -1.1%, 0.71x, 0.62x | -3.6%, 0.86x, 0.51x | +0.8%, 1.77x, 0.68x |
| pressa -8 against brotli -11 | -1.4%, 2.26x, 1.61x | +0.6%, 2.95x, 1.25x | -2.7%, 3.76x, 1.39x | +3.3%, 6.54x, 1.50x |
| pressa -10 against brotli -11 | -7.0%, 10.60x, 0.02x | -13.8%, 7.06x, 0.01x | -7.2%, 4.23x, 0.01x | -23.1%, 13.82x, 0.01x |

And for messages of 1 KB with 64 KiB to refer to:

| | English text | source code | JSON | logs |
|---|---|---|---|---|
| pressa -1 against lz4 | -9.0%, 0.56x, 0.54x | -9.1%, 0.79x, 0.58x | -1.6%, 0.76x, 0.30x | -5.1%, 0.92x, 0.60x |
| pressa -2 against zstd -1 | -12.5%, 1.28x, 1.00x | -15.7%, 1.60x, 0.99x | +4.2%, 1.38x, 0.65x | -14.7%, 1.38x, 0.87x |
| pressa -3 against zstd -3 | -5.4%, 0.90x, 1.24x | -13.9%, 0.69x, 1.01x | +1.7%, 0.46x, 0.60x | -15.6%, 0.53x, 0.86x |
| pressa -4 against zstd -5 | -5.7%, 1.05x, 1.17x | -15.8%, 0.90x, 0.97x | -6.5%, 0.93x, 0.70x | -20.3%, 1.04x, 0.90x |
| pressa -5 against zstd -7 | -4.3%, 1.54x, 1.02x | -9.7%, 1.34x, 0.87x | -4.7%, 1.49x, 0.71x | -14.7%, 1.80x, 1.05x |
| pressa -6 against zstd -9 | -4.5%, 1.91x, 1.14x | -10.3%, 1.61x, 0.88x | -4.7%, 1.60x, 0.63x | -13.4%, 2.08x, 1.08x |
| pressa -8 against zstd -19 | -2.0%, 0.77x, 0.94x | -7.1%, 0.82x, 0.90x | -3.4%, 0.64x, 0.49x | -7.4%, 1.50x, 0.96x |
| pressa -8 against brotli -11 | -3.6%, 6.20x, 2.74x | -7.3%, 5.71x, 2.51x | -3.0%, 4.56x, 1.32x | -8.5%, 8.02x, 2.67x |
| pressa -10 against brotli -11 | -23.2%, 10.07x, 0.04x | -25.9%, 10.76x, 0.02x | -10.8%, 4.26x, 0.01x | -34.5%, 11.60x, 0.02x |

All levels, messages of 16 KB and both sizes of history are in
[bench/history.csv](bench/history.csv). Level 9 is not there because it does the same as
level 8. Each side of a connection takes this much memory, apart from the
buffers of the program that uses it:

| History | level 1 | levels 2 to 4 | levels 5 to 7 | level 8 | level 10 | to decompress |
|---|---:|---:|---:|---:|---:|---:|
| 64 KiB | 0.3 MB | 0.8 to 1.3 MB | 1.3 MB | 5 MB | 4.6 MB | 0.3 MB, level 10 4 MB |
| 256 KiB | 0.3 MB | 1 to 2.3 MB | 2.3 MB | 7 MB | 5 MB | 0.6 MB, level 10 4.3 MB |
| 4 MiB | 0.3 MB | 5 to 6.2 MB | 9 to 22 MB | 42 MB | 8.4 MB | 6.5 MB, level 10 8 MB |

Level 1 remembers 64 KiB at most. Nothing is allocated once these are there.

### New versions of a file

What it takes to go from one version to the next, in bytes, for
typescript.js 5.6.2 to 5.6.3 (9.0 MB), the data of browser-compat-data 5.6.20 to 5.6.21
(15.8 MB), Go's compiler 1.23.4 to 1.23.5 (19.8 MB), the Biome program, which is written
in Rust, 1.9.3 to 1.9.4 (28.7 MB), and a tar of Go's source code 1.23.4 to 1.23.5 (114 MB):

| | typescript.js | JSON | Go program | Rust program | Go source |
|---|---:|---:|---:|---:|---:|
| zstd -1 --patch-from | 71,917 | 10,352 | 1,147,947 | 7,204,550 | 27,997 |
| zstd -3 --patch-from | 67,056 | 9,675 | 1,246,724 | 6,690,790 | 36,059 |
| zstd -22 --patch-from | 37,782 | 4,129 | 700,351 | 4,188,171 | 26,552 |
| xdelta3 -9 | 46,887 | 4,022 | 1,174,778 | 6,055,461 | 6,567 |
| bsdiff 4.3 | 55,504 | 4,696 | 205,833 | 4,746,261 | 7,278 |
| HDiffPatch, LZMA2 -9 | 42,226 | 3,837 | 229,908 | 3,649,967 | 5,879 |
| **pressa -1** | 55,020 | 3,054 | 291,239 | 5,011,308 | 6,777 |
| **pressa -3** | 49,555 | 2,956 | 69,484 | 3,574,253 | 6,544 |
| **pressa -9** | 38,942 | 2,644 | 58,458 | 2,858,909 | 5,844 |
| **pressa -10** | 35,706 | 2,392 | 50,834 | 2,794,685 | 5,710 |

And how fast they are made and applied, in MB/s of the new version:

| | typescript.js | JSON | Go program | Rust program | Go source |
|---|---:|---:|---:|---:|---:|
| zstd -1 --patch-from | 604, 7693 | 737, 7999 | 362, 2508 | 223, 1136 | 703, 6293 |
| zstd -3 --patch-from | 501, 7390 | 646, 7913 | 248, 2341 | 136, 1063 | 623, 6267 |
| zstd -22 --patch-from | 2.3, 7923 | 3.8, 6895 | 0.9, 2351 | 0.7, 821 | 2.3, 6218 |
| xdelta3 -9 | 45, 452 | 99, 527 | 9, 165 | 3, 54 | 130, 497 |
| bsdiff 4.3 | 3, 151 | 2, 198 | 2, 141 | 1, 29 | 2, - |
| HDiffPatch, LZMA2 -9 | 10, 904 | 16, 1582 | 8, 660 | 2, 115 | 10, 1143 |
| **pressa -1** | 457, 3336 | 783, 3809 | 252, 1610 | 62, 744 | 504, 3782 |
| **pressa -3** | 389, 3197 | 833, 3970 | 129, 255 | 51, 229 | 544, 3975 |
| **pressa -9** | 32, 2949 | 366, 1453 | 75, 268 | 12, 200 | 454, 2416 |
| **pressa -10** | 23, 80 | 361, 1323 | 70, 194 | 10, 119 | 411, 2364 |

pressa and zstd 1.6.0 were measured in memory with one thread: the median of three
rounds, each the best of three, but zstd -22 only once. xdelta3 3.0.11 and bsdiff are whole runs of
the program with its files, so their real speed is a little higher. HDiffPatch ran once,
in its Python package 2.6.0. All levels are in [bench/patch.csv](bench/patch.csv).

Both sides hold both versions in memory. On top of that, making a patch takes a quarter to
half as much as the old version, and what the level needs for the bytes that are new: the
command took 58 MB for the Go program at level 3, of which its two versions are 40 MB,
and 170 MB for the Rust program at level 9, of which they are 57 MB. Applying
takes about the size of what is new, and up to 17 MB. Addresses are only predicted in
x86 programs and in tables beside code, so programs for ARM64 gain less.

### Logs

Eight logs, split into columns with `--logs`. Seven come from the public logs of a
Kubernetes test run: audit events in JSON, and what the API server, the kubelet, the
controller manager and containerd wrote, each cut to 32 MiB if it was longer. The layout
was designed with the first part of each. The second parts of two are here too, which it was
not, and they gain as much. The eighth is a tar of 16 small logs of other kinds from Loghub.
Percent of the original size:

| | audit | API server | kubelet | controller | containerd | audit, part 2 | kubelet, part 2 | Loghub |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| zstd -1 | 6.60 | 12.03 | 7.86 | 8.27 | 9.78 | 6.69 | 7.96 | 9.80 |
| zstd -3 | 5.56 | 12.32 | 6.90 | 7.78 | 9.45 | 5.67 | 7.04 | 10.11 |
| zstd -19 | 3.18 | 8.33 | 3.92 | 4.25 | 6.79 | 3.29 | 3.95 | 7.40 |
| xz -9 | 3.42 | 8.87 | 4.47 | 5.03 | 6.86 | 3.50 | 4.51 | 7.23 |
| brotli -11 | 3.13 | 8.00 | 3.83 | 4.15 | 6.37 | 3.22 | 3.85 | 6.87 |
| pressa -3 | 5.26 | 11.52 | 6.76 | 7.45 | 9.19 | 5.38 | 6.88 | 9.69 |
| pressa -9 | 2.87 | 7.70 | 3.50 | 4.01 | 5.72 | 2.98 | 3.48 | 6.46 |
| **pressa -1 --logs** | 5.56 | 7.62 | 4.71 | 4.11 | 7.41 | 5.74 | 4.84 | 10.02 |
| **pressa -3 --logs** | 2.84 | 6.10 | 2.81 | 2.72 | 4.71 | 2.98 | 2.85 | 6.40 |
| **pressa -5 --logs** | 2.56 | 5.88 | 2.56 | 2.56 | 4.55 | 2.68 | 2.60 | 6.06 |
| **pressa -9 --logs** | 2.21 | 5.59 | 2.19 | 2.29 | 4.06 | 2.31 | 2.22 | 5.37 |
| **pressa -10 --logs** | 2.15 | 5.41 | 2.11 | 2.20 | 3.89 | 2.25 | 2.14 | 5.23 |

And the speed in MB/s, over the first five together:

| | Compression | Decompression |
|---|---:|---:|
| zstd -1 | 737 | 1798 |
| zstd -3 | 512 | 1852 |
| zstd -19 | 1.6 | 2124 |
| xz -9 | 3.8 | 248 |
| brotli -11 | 0.6 | 944 |
| pressa -3 | 598 | 2700 |
| pressa -9 | 3.1 | 1138 |
| **pressa -1 --logs** | 241 | 522 |
| **pressa -3 --logs** | 222 | 501 |
| **pressa -5 --logs** | 193 | 510 |
| **pressa -9 --logs** | 21 | 469 |
| **pressa -10 --logs** | 15 | 150 |

One thread; the best of two runs, or of four up to level 7 and for all levels with `--logs`,
but the slow ones compressed only once. All levels are in [bench/logs.csv](bench/logs.csv).

Blocks have to be large for this: what was learnt about the lines starts again in each. On
the kubelet's second part, pressa -3 makes 56% less with blocks of 32 MiB, 43% less with 4
MiB, 29% less with 1 MiB, and nothing with 64 KiB. So it is not for short messages,
and a stream that is flushed often gains little.

There are programs made only for logs, and pressa has not been measured against those.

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
- **Small messages**: zstd -3 compresses up to 1.3 times as fast as pressa -3, and zstd
  -19 and -22 up to 2.3 times as fast as pressa -8 and -9, or 3 times at 16 KB. zstd
  decompresses some of them up to 1.5 times as fast. lz4's files are up to 5% smaller
  than those of pressa -1 at 4 KB for English text and JSON. brotli -11's are 4% to 11%
  smaller than those of pressa -9. Only pressa -10 beats them, and it takes 32 to 83
  times as long to decompress. At 64 KB brotli -11 is still 2.5% smaller on JSON.
- **Messages on one connection**: lz4 and zstd decompress them faster, mostly 1.1 to 2
  times, and lz4 over 3 times on JSON. lz4 compresses them up to 1.8 times as fast as
  pressa -1. With 64 KiB to refer to, zstd -3 compresses up to 2.6 times as fast as
  pressa -3, because that has to move its tables so often: 256 KiB is better there. At
  16 KB zstd -19 and brotli -11 make up to 5% and 9% less than pressa -8, and zstd -1
  to -9 up to 2% less than pressa -2 to -6 on some of the data. At 1 KB with 64 KiB zstd -1
  and -3 make 4% and 2% less than pressa -2 and -3 on JSON. Level 10 is smaller than all
  of them, but it takes as long to decompress as to compress: about 1 ms for 4 KB.
- **New versions of a file**: zstd -1 makes patches 1.3 to 3.6 times as fast as pressa -1 on
  all but JSON, and applies them 1.5 to 2.3 times as fast. Patches for programs are applied
  at only 230 to 260 MB/s from pressa -3, and 5 to 9 times as fast from zstd -3. On
  typescript.js, the patches of zstd -19 and -22 are 1% and 3% smaller than those of
  pressa -9. Where a lot is new, as in the Rust program, pressa -9 makes only 12 MB/s.
- **Logs in columns**: `--logs` makes level 3 compress at 0.3 to 0.5 times the speed it has
  without, and decompress at 0.1 to 0.3 times. zstd decompresses logs 3 to 6 times as
  fast. Level 1 with `--logs` is 2% larger than zstd -1 on the small logs from Loghub.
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
git tag v0.2.0 && git push origin v0.2.0                              # pressa
git tag pressa-screen-v0.1.0 && git push origin pressa-screen-v0.1.0  # pressa-screen
```

## License

Apache-2.0. See [LICENSE](LICENSE).
