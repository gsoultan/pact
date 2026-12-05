# pact

pact is a lossless compression library and command-line tool written in Go.
Its goal is to beat today's best general-purpose codecs on the ratio and
speed trade-off, while keeping CPU and memory low. It is also meant to serve
real-time uses, such as screen sharing in Argus.

**Status: v0.2 work in progress.** The format can still change. The numbers
below are honest: pact does not beat zstd yet. They are the baseline that the
next versions are measured against.

## Use

```go
import "github.com/gsoultan/pact"

frame := pact.Compress(nil, data, &pact.Options{Level: 3})
data, err := pact.Decompress(nil, frame, nil)
```

```sh
go install github.com/gsoultan/pact/cmd/pact@latest
pact -l 3 file          # writes file.pact
pact -d file.pact       # writes file
```

Levels go from 1 (fastest) to 9 (smallest). Blocks are 4 MiB and
independent, so compression and decompression use every core by default
(`Options.Concurrency`, or `-T` on the command line). Each block carries a
CRC-32C unless `NoChecksum` is set. Decompress checks every length against
limits before it allocates, and its decoders are fuzz-tested.

## Design

- **Container**: magic, version, then independent blocks with lengths and a
  checksum. See [docs/format.md](docs/format.md).
- **Balanced engine** (`internal/engine/lz`): LZ77 with three repeat
  offsets, hash-chain match finding, lazy matching and backward extension.
- **Entropy** (`internal/fse`): table-based ANS (tANS) with two interleaved
  states, so the decoder can overlap table lookups.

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
the same machine; pact is measured with `cmd/pactbench`, which prints the
same columns. Speeds are MB/s of input. Raw results are in
[bench/](bench/).

| Codec | Ratio (% of input) | Compress MB/s | Decompress MB/s |
|---|---:|---:|---:|
| lz4 1.11.0 | 47.32 | 667 | 3182 |
| zstd 1.6.0 -1 | 34.53 | 513 | 1472 |
| **pact -1** | 35.76 | 142 | 301 |
| libdeflate 1.26 -6 | 31.85 | 97 | 962 |
| zstd 1.6.0 -3 | 31.20 | 188 | 1273 |
| **pact -3** | 31.81 | 60 | 330 |
| **pact -4** | 31.13 | 47 | 299 |
| zstd 1.6.0 -5 | 29.60 | 132 | 1193 |
| **pact -5** | 30.64 | 36 | 306 |
| **pact -9** | 30.08 | 9 | 232 |
| zstd 1.6.0 -9 | 27.87 | 58 | 614 |
| brotli 1.2.0 -5 | 28.10 | 45 | 348 |
| zstd 1.6.0 -19 | 24.93 | 1.9 | 735 |
| brotli 1.2.0 -11 | 23.82 | 0.6 | 374 |

What this says today: pact's ratio sits about 1 point behind zstd at the same
level, and it runs 3 to 4 times slower. The ratio gap mostly comes from
independent 4 MiB blocks and simple parsing; the speed gap from Go code that
has had one profiling pass. Both are the v0.3 targets.

## Development

```sh
go test ./...
go test ./internal/engine/lz -run=^$ -fuzz=FuzzRoundTrip -fuzztime=1m
PACT_BENCH=/path/to/file go test -run=^$ -bench=Silesia .
go run ./cmd/pactbench -levels 1,3,5 /path/to/silesia.tar
```

## License

Apache-2.0. See [LICENSE](LICENSE).
