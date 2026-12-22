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
| type     | 1    | `0` raw, `1` lz, `3` bwt (`2` is retired)          |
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

## Bit streams

Every bit stream is backward. The writer appends bits LSB-first, last item
first, then a single 1 bit as an end mark, then zero padding to a byte. The
reader finds the highest set bit of the last byte and reads bits downward
from just below it. A read of `n` bits returns them as an integer whose most
significant bit is the highest-positioned bit. A stream is valid only if the
reader ends exactly at bit 0.

## lz body

```
varint  literal count
varint  sequence count
literal section
if sequence count > 0:
    table header  literal-length codes
    table header  match-length codes
    table header  offset codes
    u32           sequence stream length
    bytes         sequence stream
```

Each sequence copies `litLen` literals, then `matchLen` bytes from `offset`
bytes back. After the last sequence the remaining literals are copied.

Values are sent as a code plus extra bits. A value below 16 is its own code
with no extra bits. Otherwise, with `hb` the index of the top set bit,
`code = 16 + (hb-4)*2 + bit(hb-1)`, followed by the low `hb-1` bits.

- Literal length: the value is the length.
- Match length: the value is `matchLen - 4`.
- Offset: 1, 2 and 3 name the first, second and third most recent offsets;
  larger values are `offset + 3`. Repeats start as 1, 4, 8 in each block.
  Using repeat 2 swaps the first two; repeat 3 moves the third to the front;
  a new offset is pushed to the front.

## Literal section

| Mode    | Byte | Contents                                               |
|---------|------|--------------------------------------------------------|
| raw     | 0    | the literals as bytes                                  |
| rle     | 1    | one byte, repeated for the whole count                 |
| huffman | 4    | max symbol, code lengths, 4 stream lengths, 4 streams  |

Huffman sections need at least 64 literals. Code lengths are 4 bits per
symbol from 0 to max symbol, low nibble first; 0 means the symbol is absent
and no length exceeds 11. The lengths must form a complete code. Codes are
canonical: shorter codes first, ties by symbol value, assigned in increasing
numeric order. The four stream lengths are u32. With `q = ceil(n/4)`, stream
`j` holds literals `j*q` to `min((j+1)*q, n)`, each read as its code.

## Table header and sequence stream

A table header is the table log (5 to 9), the max symbol, then a varint
normalised count for each symbol from 0 to max symbol. Counts sum to
`1 << tableLog`. Symbols are spread over the table with step
`(size>>1) + (size>>3) + 3`, starting at 0, symbol by symbol in increasing
order. For each table position `u` holding symbol `s`, taking the counts of
`s` in order starting from its normalised count `x`: `nbBits = tableLog -
floor(log2(x))` and `newState = (x << nbBits) - size`.

The sequence stream is read as: the literal-length state, the offset state
and the match-length state (each `tableLog` bits of its table). Then for each
sequence: look up the three codes from the current states; read the offset
extra bits, the match-length extra bits and the literal-length extra bits;
then read `nbBits` for the literal-length, match-length and offset states in
that order, each new state being `newState + bits`. All three states must be
0 at the end.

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
