# pact frame format, version 2 (draft)

All integers are little-endian. `varint` is unsigned LEB128. This format may
change before v1.0.

## Frame

| Field        | Size | Meaning                                             |
|--------------|------|-----------------------------------------------------|
| magic        | 4    | `PACT`                                              |
| version      | 1    | `2`                                                 |
| flags        | 1    | bit 0: blocks carry a CRC-32C; bit 1: content size unknown; other bits must be 0 |
| block log    | 1    | log2 of the largest raw block, 16 to 26             |
| content size | 8    | total bytes the frame decompresses to; 0 when bit 1 is set |
| blocks       | ...  | zero or more blocks                                 |
| end          | 1    | `0xFF`                                              |

## Block

| Field    | Size | Meaning                                            |
|----------|------|----------------------------------------------------|
| type     | 1    | `0` raw, `3` bwt, `4` lz (`1` and `2` are retired and refused) |
| raw len  | 4    | bytes this block expands to, at most 1<<blocklog   |
| body len | 4    | bytes of body; equals raw len for a raw block, and is less than raw len for an lz or bwt block |
| body     | ...  | raw bytes, an lz body or a bwt body                |
| crc      | 4    | CRC-32C (Castagnoli) of the raw bytes, if flagged  |

Blocks are independent: no match reaches into an earlier block. Encoders and
decoders may process blocks in parallel. When the content size is known, the
raw lengths must sum to it.

A streaming encoder that does not know the total in advance sets flags bit 1
and writes 0 as the content size; the content size is then the sum of the
raw lengths. Any block may be shorter than `1 << blocklog`, so a streaming
encoder can end a block early to flush what it has. A decoder may stop
reading at the end byte, so frames can be sent back to back on one stream.

## lz body

An lz body is a list of chunks that ends with the body. A chunk is a list of
sequences: copy `ll` literals, then `ml` bytes from `off` bytes back. After its
last sequence, the literals left in the chunk are copied. A match may reach
back to the start of the block and may overlap what it writes.

```
u8       flags: bit 0 literals are deltas, bit 1 offsets are plain u16;
         other bits must be 0
varint   literals, at most 2^18
varint   sequences, at most 2^16; not 0 when there are no literals either
section  literals
if sequences > 0:
    varint   new offsets, at most one a sequence
    varint   length bytes, at most two a sequence
    varint   long length bytes, at most eight a sequence
    section  commands, one byte a sequence
    section  length bytes
    offsets  see below
    bytes    long length bytes
```

The encoder ends a chunk after about 256 KiB of raw data; a decoder must not
rely on that.

### Commands and lengths

| Bits | Field        | Meaning                                              |
|------|--------------|------------------------------------------------------|
| 0-1  | literals     | 0 to 2: the count; 3: 3 plus a length byte           |
| 2-5  | match length | 0 to 14: the length less 3; 15: 18 plus a length byte |
| 6-7  | offset       | 0, 1, 2: the last, second and third most recent offset; 3: the next new offset |

The offset a sequence uses moves to the front of the recent list and the ones
that were ahead of it move back by one; a new offset pushes the third out. The
list starts as 1, 4, 8 in each block and carries over from chunk to chunk.

A sequence takes its literal length byte first, then its match length byte. A
length byte below 224 is the value. A larger one takes more bytes, little
endian, from the long length bytes:

| Length byte `b` | Long bytes `x` | Value                              |
|-----------------|----------------|------------------------------------|
| 224 to 239      | 1              | `224 + ((b - 224) << 8) + x`       |
| 240 to 247      | 2              | `4320 + ((b - 240) << 16) + x`     |
| 248 to 254      |                | not valid                          |
| 255             | 4              | `x`, below 2^28                    |

### Offsets

With flag bit 1 set, each new offset is a u16.

Otherwise the offsets are a section of symbols, one a new offset, then a varint
`n` and `n` bytes of extra bits. An offset is sent as `v = off + 7`. With `t`
the position of the top bit of `v`, the symbol is `(t - 3) * 8 + (v & 7)`, and
the `t - 3` bits of `v` between its top bit and its low three bits are the
extra bits. Symbols above 191 are not valid. The extra bits are packed LSB
first, from the first byte on, and must need exactly `n` bytes.

An offset of 0, or one that reaches before the block, is not valid. The
commands must use up the length bytes, new offsets and long length bytes
exactly, and must not take more literals than there are.

### Delta literals

With flag bit 0 set, each literal is sent as its difference, modulo 256, from
the byte at the most recent offset: the one in front of the recent list before
the sequence's own offset is applied. Where that is before the block, the
difference is from 0. The literals after the last sequence follow the same
rule.

## Sections

A section holds a known number of bytes `n`, called symbols here.

| Mode | Contents                                                          |
|------|-------------------------------------------------------------------|
| 0    | the `n` bytes                                                     |
| 1    | one byte, repeated `n` times                                      |
| 2    | code lengths, then streams                                        |
| 3    | streams, coded with the code of the last mode 2 section of the same kind in this block |

The mode is one byte. The kinds are literals, commands, length bytes and offset
symbols. Modes 2 and 3 need at least 32 symbols, and mode 3 needs an earlier
mode 2 section.

**Streams.** There are `s = 8` streams when `n` is 1024 or more, and otherwise
2. First come the lengths of all but the last stream, a u16 each, then the
length of all streams together, 3 bytes, then the streams. With
`q = ceil(n / s)`, stream `j` holds symbols `j*q` to `min((j+1)*q, n)`.

A stream is backward. The writer appends the last symbol's code first, least
significant bits first, then ends with a single 1 bit and zeros up to a byte.
The reader finds the highest set bit of the last byte and reads down from just
below it, so it meets the first symbol first, and the most significant bit of
each code first. It must end exactly at bit 0.

**Codes.** No code is longer than 11 bits, and the lengths must form a complete
code. Codes are canonical, with the longer codes at the low values: sort the
symbols by length, longest first, ties by symbol value, and give each the next
free value, counted in units of its own length.

**Code lengths.** One byte `max`, the highest symbol present, one byte with the
number of bytes that follow, then a forward bit stream, LSB first. It starts
with 14 lengths of 3 bits for a small code of up to 7 bits, built the same way
and written with the most significant bit of each code first. Then come the
lengths of symbols 0 to `max` in that code: 0 to 11 are a length, 12 means 2
to 9 absent symbols (3 more bits), and 13 means 10 to 137 of them (7 more
bits). They must end exactly at `max`.

## bwt body

A bwt block expands to at most 16,777,214 bytes.

```
u32 x K  piece rows, little endian, each in 1..=raw len
chunks   coded transform
```

The transform is the Burrows-Wheeler transform of the block: the last column
of its sorted rotations, with the suffixes ordered as if the block ended in a
symbol smaller than every byte. The block is cut into K pieces: one below
65,536 bytes, and otherwise 8 pieces of `2 * ceil(raw len / 16)` bytes, the
last one shorter. Piece row `i` is the row of the rotation that starts at the
piece's first byte, so row 0 is the primary index. A decoder may walk the
pieces side by side.

The transform is coded as a list of runs. Each run is, in order:

1. a yes/no answer: is its byte the one from before the last run?
2. if not, the byte, as two 16-way symbols, high half first;
3. its length, as a 16-way symbol and that symbol's plain bits.

| Length symbol | 0 to 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 |
|---|---|---|---|---|---|---|---|---|---|
| Shortest length | 1 to 8 | 9 | 11 | 15 | 23 | 39 | 71 | 135 | 391 |
| Plain bits | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 8 | 15 |

A run longer than 33,158 bytes is cut into several.

The runs are coded in chunks of 32,768, the last one shorter. A chunk is a
u64 rANS state followed by u32 words. The state starts in 2^31 to 2^63-1.
Probabilities are out of 2^15. To read a span `[start, start + width)`, take
`v`, the low 15 bits of the state, find the span that holds it, and set the
state to `width * (state >> 15) + v - start`; if that is below 2^31, shift it
up 32 bits and add the next word. `n` plain bits are a span of width
`2^(15-n)`. The state is exactly 2^31 at the end of a chunk, and the last
chunk ends at the end of the body.

The spans come from an adaptive model that the decoder mirrors exactly. Its
tables, contexts, update rules and constants are part of the format;
`src/cm.rs` is their definition until the format is frozen. A decoder rejects
a body shorter than raw len / 32768, a run that passes the end of the block,
and a chunk that breaks the rules above.
