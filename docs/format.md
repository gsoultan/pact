# pact frame format, version 1 (draft)

All integers are little-endian. `varint` is unsigned LEB128, as Go's
`encoding/binary.AppendUvarint` writes it. This format may change before v1.0.

## Frame

| Field     | Size | Meaning                                              |
|-----------|------|------------------------------------------------------|
| magic     | 4    | `PACT`                                               |
| version   | 1    | `1`                                                  |
| flags     | 1    | bit 0: blocks carry a CRC-32C; other bits must be 0  |
| block log | 1    | log2 of the largest raw block, 16 to 26              |
| blocks    | ...  | zero or more blocks                                  |
| end       | 1    | `0xFF`                                               |

## Block

| Field    | Size   | Meaning                                         |
|----------|--------|-------------------------------------------------|
| type     | 1      | `0` raw, `1` lz                                 |
| raw len  | varint | bytes this block expands to, at most 1<<blocklog |
| body len | varint | bytes of body                                   |
| body     | ...    | raw bytes, or an lz body                        |
| crc      | 4      | CRC-32C (Castagnoli) of the raw bytes, if flagged |

Blocks are independent: no match reaches into an earlier block. Encoders and
decoders may process blocks in parallel.

## lz body

```
varint  literal count
varint  sequence count
section literals
section literal-length codes
section match-length codes
section offset codes
u32     extra-bits length, then that many bytes of forward bit stream
```

Each sequence copies `litLen` literals, then `matchLen` bytes from `offset`
bytes back. After the last sequence the remaining literals are copied.

Values are sent as a code plus extra bits. A value below 16 is its own code
with no extra bits. Otherwise, with `hb` the index of the top set bit,
`code = 16 + (hb-4)*2 + bit(hb-1)`, followed by the low `hb-1` bits.
The extra-bits stream holds, per sequence, the extra bits of the literal
length, the match length and the offset, in that order, read LSB-first.

- Literal length: the value is the length.
- Match length: the value is `matchLen - 4`.
- Offset: 1, 2 and 3 name the first, second and third most recent offsets;
  larger values are `offset + 3`. Repeats start as 1, 4, 8 in each block.
  Using repeat 2 swaps the first two; repeat 3 moves the third to the front;
  a new offset is pushed to the front.

## Section

| Mode | Byte | Contents                                                  |
|------|------|-----------------------------------------------------------|
| raw  | 0    | the symbols as bytes                                      |
| rle  | 1    | one symbol, repeated for the whole count                  |
| tANS | 2    | table log (5 to 12), max symbol, varint normalised counts, u32 stream length, backward bit stream |

The normalised counts sum to `1 << tableLog`. Symbols are spread over the
table with step `(size>>1) + (size>>3) + 3`. The stream is written last
symbol first with two interleaved states (symbol `i` uses state `i & 1`) and
ends with a 1 bit that marks its end. The decoder reads state 0 then state 1
(each `tableLog` bits) from that mark backward, then for each symbol reads
`nbBits` from the table entry. Both states and the bit position must reach
zero together.
