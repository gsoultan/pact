# pressa frame format, version 3 (draft)

All integers are little-endian. `varint` is unsigned LEB128. This format may
change before v1.0.

## Frame

| Field        | Size | Meaning                                             |
|--------------|------|-----------------------------------------------------|
| magic        | 3    | `PAC`                                               |
| descriptor   | 1    | bit 0: blocks carry a CRC-32C; bit 1: content size unknown; bits 2-5: log2 of the largest raw block, less 16, at most 10, or 11 to 14 for [blocks that follow each other](#blocks-that-follow-each-other), or 15 for [patches](#patches), which go on in another way; bits 6-7: `3`, the version |
| content size | 1-10 | varint, the bytes the frame decompresses to; not there with bit 1 |
| blocks       | ...  | zero or more blocks                                 |
| end          | 1    | `0xFF`, only with bit 1                             |

A frame that says its content size ends when its blocks add up to that.

## Block

| Field    | Size | Meaning                                            |
|----------|------|----------------------------------------------------|
| type     | 1    | `0` raw, `3` bwt, `4` lz, `5` deep, `7` [columns](#columns-body) (`1` and `2` are retired and refused); `36` lz and `38` mix, both after the dictionary; 8 more for a bwt, lz or deep block that is filtered; 16 more if there is a raw len |
| raw len  | 0-4  | varint, bytes this block expands to, not 0         |
| body len | 1-4  | varint, bytes of body, not 0 and less than the raw length; not there for a raw block |
| body     | ...  | raw bytes, or a body of the block's type; in a filtered block, the filter's side information comes first |
| crc      | 4    | CRC-32C (Castagnoli) of the raw bytes, if flagged  |

A block without a raw len expands to as much as a block can: `1 << blocklog`
bytes, or all that is left of the content size if that is less. A raw len may
not be more than that.

Blocks are independent: no match reaches into an earlier block. Encoders and
decoders may process blocks in parallel. Only the frames described
[at the end](#blocks-that-follow-each-other) are different.

Blocks of types 36 and 38 come after the [dictionary](#dictionary). They have at
most 65,536 raw bytes and are never filtered.

A streaming encoder that does not know the total in advance sets bit 1 of the
descriptor; the content size is then the sum of the raw lengths. Any block may be shorter than `1 << blocklog`, so a streaming
encoder can end a block early to flush what it has. A decoder may stop
reading at the end of a frame, so frames can be sent back to back on one stream.

The body of a filtered block expands to other bytes than the block's own, and
maybe to fewer. See [Filtered blocks](#filtered-blocks).

## Dictionary

The dictionary is a text of 32,768 bytes that every decoder has, for messages too
short to have much to refer to. In a block of type 36 or 38, everything works as if
the block had begun with the dictionary and that part had been decoded already:
offsets may reach into it, and the bytes before the block's first are its last.

It is kept in `src/dict.bin`, as the body of a deep block. Its CRC-32C is
`eb6ff2e3`. It can never change, since frames could not be read without it.

Most of it was chosen by a program from text that was published as open source:
source files, data and documentation of npm packages, Python packages, Rust
crates and Go modules, the Python standard library, and the documentation of
PostgreSQL, SQLite, Rust and Python. Lines with names, addresses or licences were
left out first, and only strings that occur in at least three unrelated packages
were kept. About the last 4 KB were written by hand: common headers of HTTP, fields
of logs and JSON, HTML, SQL and English words.

None of the files that the benchmarks use were among the sources. Three of the npm
packages, `eslint`, `next` and `react`, are also in the JSON benchmark, which has
what the npm registry says about them. What the dictionary saves there is the same
as for packages that it was not made from.

## lz body

An lz body is a list of chunks that ends with the body. A chunk is a list of
sequences: copy `ll` literals, then `ml` bytes from `off` bytes back. After its
last sequence, the literals left in the chunk are copied. A match may reach
back to the start of the block and may overlap what it writes.

```
u8       flags: bit 0 literals are deltas, bit 1 near chunk, bit 2 small chunk,
         bit 3 long length bytes in a small chunk, bit 4 split length bytes,
         bit 5 high offset symbols; other bits must be 0
varint   literals, at most 2^18
varint   sequences, at most 2^16; not 0 when there are no literals either
section  literals
if sequences > 0:
    varint   new offsets, at most one a sequence
    varint   length bytes, at most two a sequence
    varint   long length bytes, at most eight a sequence
    if flag bit 4:
        varint   those of the length bytes that are for literals, at most one a
                 sequence
    section  commands, one byte a sequence
    if flag bit 4:
        section  length bytes for literals
    section  length bytes, all or the others
    offsets  see below
    bytes    long length bytes
```

Near chunks and small ones have another layout, see below. With flag bit 1, no
other flag but bit 2 may be set.

The encoder ends a chunk after about 256 KiB of raw data; a decoder must not
rely on that.

A chunk with sequences takes memory to decode: one byte for each symbol of those
of its sections that are not raw, and 32 or 8 more for literals and for each
section of length bytes.
If those are more than 32,768 symbols, the block must go on behind the chunk for
as many bytes and 64 more. A decoder can then unpack them in the part of its
output that is still to be written, and needs no large buffers.

### Near chunks

With flag bit 1 nothing is coded, and a chunk has this layout:

```
u8       flags
u32      literals
u24      length bytes, at most 2^24 as the next three
u24      new offsets
u24      long length bytes
u24      sequences; not 0 when there are no literals either
bytes    literals
bytes    length bytes
u16 x n  new offsets, less 1
bytes    long length bytes
bytes    commands, one a sequence
```

With flag bit 2 the five numbers are a varint each, at most 2^24. That is also
the limit of the number of literals then. The first sequence of a chunk must
take a new offset. Near chunks neither use nor change the recent offsets of the
others.

| Bits | Field        | Meaning                                              |
|------|--------------|------------------------------------------------------|
| 0-2  | literals     | 0 to 6: the count; 7: 7 plus a length byte           |
| 3-6  | match length | 0 to 14: the length less 4; 15: 19 plus a length byte |
| 7    | offset       | 0: that of the sequence before; 1: the next new offset |

Length bytes work as described [below](#commands-and-lengths). All parts must
be used up exactly.

### Small chunks

With flag bit 2 a chunk has 1 to 1023 sequences and this layout:

```
u8       flags
varint   literals, at most 2^18
varint   sequences
u8       modes: bits 0-1 literals, 2-3 commands, 4-5 length bytes, 6-7 offset
         symbols
bytes    literals, commands, length bytes and offset symbols: sections without
         their modes
bytes    extra bits of the offsets
if flag bit 3:
    varint   long length bytes, at most eight a sequence
    bytes    long length bytes
```

The modes are those of sections, except that 3 here stands for mode 4. How many
length bytes and new offsets there are follows from the commands, and how many
bytes of extra bits from the offset symbols. Flag bit 3 must be 0 in other
chunks, and flag bit 4 in small ones.

### Commands and lengths

| Bits | Field        | Meaning                                              |
|------|--------------|------------------------------------------------------|
| 0-1  | literals     | 0 to 2: the count; 3: 3 plus a length byte           |
| 2-5  | match length | 0 to 14: the length less 3; 15: 18 plus a length byte |
| 6-7  | offset       | 0, 1, 2: the last, second and third most recent offset; 3: the next new offset |

The offset a sequence uses moves to the front of the recent list and the ones
that were ahead of it move back by one; a new offset pushes the third out. The
list starts as 1, 4, 8 in each block and carries over from chunk to chunk.

A sequence takes its literal length byte first, then its match length byte, from
the same section or, with flag bit 4, each from its own. A length byte below 224 is the value. A larger one takes more bytes, little
endian, from the long length bytes:

| Length byte `b` | Long bytes `x` | Value                              |
|-----------------|----------------|------------------------------------|
| 224 to 239      | 1              | `224 + ((b - 224) << 8) + x`       |
| 240 to 247      | 2              | `4320 + ((b - 240) << 16) + x`     |
| 248 to 254      |                | not valid                          |
| 255             | 4              | `x`, below 2^28                    |

### Offsets

The new offsets are a section of symbols, one a new offset, then a varint
`n` and `n` bytes of extra bits. An offset is sent as `v = off + 7`. With `t`
the position of the top bit of `v`, the symbol is `(t - 3) * 8 + (v & 7)`, and
the `t - 3` bits of `v` between its top bit and its low three bits are the
extra bits. With flag bit 5, the symbol is `(t - 3) * 8` plus the three bits below
the top one, and the `t - 3` bits below those are the extra bits. Symbols above 191 are not valid. The extra bits are packed LSB
first, from the first byte on, and must need exactly `n` bytes.

An offset of 0, or one that reaches before the block, or before the dictionary if
the block comes after that, is not valid. The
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
| 4    | streams, coded with the fixed code of the kind; not in a deep body |
| 5    | a map, the lengths of up to four codes, then streams coded with those |

The mode is one byte. The kinds are literals, commands, length bytes and offset
symbols, and length bytes for literals where those have a section of their own.
In a deep body the shares count as literals. Modes 2 and 3 need at
least 32 symbols, mode 4 at least 8, mode 5 at least 1024, and mode 3 needs an earlier mode 2
section. A section of 0
symbols still has its mode byte, and in mode 1 the byte after it.

**Streams.** There are `s = 8` streams when `n` is 1024 or more, 2 when it is 128
or more, and otherwise one. With eight, first come the lengths of all but the
last stream, a u16 each, then the length of all streams together, 3 bytes, then
the streams. Otherwise the lengths come first as varints, at most 1024 each. With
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

**Codes by the symbol before.** In mode 5 the code of a symbol depends on the one
before it in the same stream, or 0 for the first of a stream. The map is a u16
with two bits for each value of the top three bits of that symbol, lowest first:
the number of the code. After it come the code lengths of codes 0 up to the
highest number in the map. Mode 3 does not refer to these.

**Code lengths.** One byte `max`, the highest symbol present, one byte with the
number of bytes that follow, then a forward bit stream, LSB first. It starts
with 14 lengths of 3 bits for a small code of up to 7 bits, built the same way
and written with the most significant bit of each code first. Then come the
lengths of symbols 0 to `max` in that code: 0 to 11 are a length, 12 means 2 to
9 absent symbols (3 more bits), and 13 means 10 to 137 of them (7 more bits).
They must end exactly at `max`.

**Fixed codes.** There is one for each of the kinds literals, commands, length
bytes and offset symbols, but none for length bytes of literals. Blocks after the
dictionary have a set of their own. The code lengths of both sets are in
`src/fixed.rs`.

## deep body

A deep body is a list of chunks of sequences like an lz body, with the same
list of recent offsets, the same offset symbols and the same long lengths. Two
things differ: a match may be as short as two bytes, and most of the body is
coded with the help of a model that learns from what the block has had so far.

```
u8        flags: bit 0 plain literals are deltas, bit 1 weights follow, bit 2
          starts for literals follow, bits 3, 4 and 5 commands, length bytes
          and offset symbols have fixed codes; other bits must be 0
u8        s: runs of this many literals or more are plain; 0: none are
varint    sequences, at most 2^16
varint    literals after the last sequence, at most 2^18; not 0 when there are
          no sequences either
varint    plain literals, at most 2^18
varint    bytes of extra bits, at most four a sequence
varint    long length bytes, at most eight a sequence
varint    words, at most 786,432
if flag bit 1:
    20 bytes  32 weights of 5 bits each, LSB first
if flag bit 2:
    section   272 shares, see Starts
u64 x 4   states, each in 2^31 to 2^63-1
u32 x n   words
if flag bit 3:
    section   commands
if flag bit 4:
    section   length bytes for runs
    section   length bytes for matches
if flag bit 5:
    section   offset symbols
if plain literals > 0:
    section   plain literals
bytes     extra bits of offsets
bytes     long length bytes
```

The states and words hold four lists, one after the other: a command for each
sequence, the length bytes, the symbols of new offsets, and the literals that
are not plain. A list with a fixed code is in its sections instead, and the
model neither sees nor learns any of it. How many length bytes and new offsets
there are follows from the commands. All literals of a run are plain or none is,
and the literals after the last sequence are a run, too. Plain literals may be
deltas, as in an lz body; the others never are.

| Bits | Field        | Meaning                                              |
|------|--------------|------------------------------------------------------|
| 0-3  | match length | 0 to 14: the length less 2; 15: 17 plus a length byte |
| 4-5  | literals     | 0 to 2: the count; 3: 3 plus a length byte           |
| 6-7  | offset       | as in an lz body                                     |

### States and words

Each byte of the four lists is coded as two halves, the high one first, through
one of the four states. A half is a symbol `h` from 0 to 15. The model says for
each symbol where its span starts, `f[h]`, with `f[0] = 0` and `f[16] = 2^15`.
To read a half from a state `x`, take `v`, the low 15 bits of `x`, find the `h`
with `f[h] <= v < f[h+1]`, and set `x` to
`(f[h+1] - f[h]) * (x >> 15) + v - f[h]`. After the second half of a byte, if
`x` is below 2^31, shift it up 32 bits and add the next word.

The first three lists are cut into four lanes of `q = floor(n / 4)` bytes,
where `n` is how many bytes the list has. They are coded side by side: byte 0
of each lane, then byte 1 of each, and so on, lane `i` through state `i`. The
up to three bytes left over come last, through states 0, 1 and 2, and continue
lane 3. The literals are in one piece. They come in the order of the output and
take turns with the states, from state 0 on in each chunk.

At the end of a chunk every state is exactly 2^31, and there are no words left.

### Rows

A row is 16 numbers `q[0]` to `q[15]`. Two rows predict each half, and the
spans are their average: `f[i] = (a[i] + b[i] + 1) >> 1`. Once the half `h` is
known, both rows learn it, before anything else is read: with
`t[i] = i + 32752` for `i > h` and `t[i] = i` for the others, each number of
the first row changes by `(t[i] - q[i]) >> 5`, and each of the second by
`(t[i] - q[i]) >> 6`. The shifts round down.

The low halves of literals have rows without the `i`: they learn from
`t[i] = 32752` for `i > h` and 0 for the others. How much the two count depends
on a weight `k` from 0 to 31: with `w = floor(k * 65535 / 31)`, `f[i]` is
`(a[i] * w >> 16) + (b[i] * (65535 - w) >> 16) + i`. There are 32 weights:
number `high` is for literals that are not the first of their run, and number
`16 + high` for those that are. All are 16 at the start of a block, and stay as
they are until a chunk brings new ones.

### Starts

What a row is at the start of a block follows from a list of 16 shares, one for
each symbol. A share is a number from 0 to 15 that stands for an amount:

| Share  | 0 | 1  | 2  | 3  | 4  | 5  | 6  | 7   | 8   | 9   | 10  | 11  | 12  | 13   | 14   | 15   |
|--------|---|----|----|----|----|----|----|-----|-----|-----|-----|-----|-----|------|------|------|
| Amount | 0 | 16 | 23 | 32 | 45 | 64 | 91 | 128 | 181 | 256 | 362 | 512 | 724 | 1024 | 1448 | 2048 |

With `s[i]` the sum of the amounts of all symbols below `i`, and `s[16]` that
of all 16, `q[i]` is `floor(s[i] * 32752 / s[16]) + i`, and the same without
the `+ i` for the low halves of literals. If all shares are 0, they count as
equal.

Each kind of byte has 17 lists: one for all rows of its high half, and one for
each `high` for the rows of its low half. Here are those of commands, of length
bytes and of offset symbols. Each digit is a share in hexadecimal, and the
first is that of symbol 0.

| Half        | Command            | Length byte, run   | Length byte, match | Offset symbol      |
|-------------|--------------------|--------------------|--------------------|--------------------|
| high        | `1dab75374427fdae` | `f643111111111111` | `fb98542232111191` | `ceeeffd111111111` |
| low, 0      | `acaaadadaaaaaaaf` | `fedcb9a889656553` | `eeeffdeccdccccbb` | `ce8d8bbddddededf` |
| low, 1      | `dfaaab765845586f` | `feecdccbbababca9` | `effeeffedefedded` | `cdcfcdcfcdcfcfcf` |
| low, 2      | `faaac8656546966f` | `fefefeedfddcdcdc` | `deeedfeeeedecdfe` | `cdbebdcecdcfcdcf` |
| low, 3      | `ffcb98666669797f` | `dcdbdbcbcfdacaca` | `efeeeeeeddddcddd` | `bdcebdbfcdcecdcf` |
| low, 4      | `eddaaaa8898778af` | `fdecebececebdbda` | `eedeeffebccccdee` | `cdcecdcfcdcfcdcf` |
| low, 5      | `dfb99b667754688e` | `dbffdaddd9dacad9` | `feddcefeddddeefe` | `cdcfcdcfcdcecdcf` |
| low, 6      | `fdbaea968566b68e` | `f9fbecf9eaebfaea` | `dddcddfececccede` | `cdcfcdcf9a9b9a9c` |
| low, 7      | `febba8655465559f` | `faebfaebeafbfafa` | `ddddddefeececdee` | `cdcfcdcfcdcfcdcf` |
| low, 8      | `feebbab8989877af` | `eafbebfafaecead9` | `efdccddddeceffee` | `cdcfcdcfcdcfcdcf` |
| low, 9      | `dfba9c656743575c` | `fdfbfcccebebdbdc` | `eeffeedededeeefd` | `cdcfcdcfcdcfcdcf` |
| low, 10     | `fdbae9768655a67d` | `fdfbdcfaecebecdb` | `dceccefecacbbbdd` | `cdcfcdcfcdcfcdcf` |
| low, 11     | `febaa865545444ad` | `ebdbdacadcd9dbf9` | `fffeebddceeefefe` | `cdcfcdcfcdcfcdcf` |
| low, 12     | `18ddcdbc9b9888af` | `fdebedffeefdfcfd` | `dfcebbdedbeecdee` | `ffffffffffffffff` |
| low, 13     | `1ccedeccab98898f` | `dcecfceadcdcecfd` | `bbacccab9decdebf` | `ffffffffffffffff` |
| low, 14     | `1acdedcba999978f` | `fba8666544433211` | `fa87543221122111` | `ffffffffffffffff` |
| low, 15     | `1bdfdebcaa98777f` | `f555555555555555` | `f222222222222222` | `ffffffffffffffff` |

Literals have no fixed lists. The first chunk of a block in which `s` is not 1
may bring them with flag bit 2: first the 16 shares for high halves, then 16
for low halves with each `high` from 0 on. If it does not, all those shares are
0. No other chunk may have that flag, and no share may be above 15.

### Contexts

What is known about a half picks its two rows. Each line below stands for a
table of its own with a row for every combination. `high` is the high half of
the same byte. `c` is the last byte in the same lane and `d` the one before it,
or 0 at the start of a lane. `hi(x)` and `lo(x)` are the halves of `x`.

| Half | First row | Second row |
|---|---|---|
| command, high | `c` | `hi(c)`, `hi(d)` |
| command, low | `high`, `c` | `high`, `lo(d)` |
| length byte, high | `m`, `hi(c)` | `m`, `k` |
| length byte, low | `m`, `high`, whether `high = hi(c)`, `lo(c)` | `m`, `high`, `k` |
| offset symbol, high | `e`, `l` | `c >> 3`, the smaller of `e` and 3 |
| offset symbol, low | `high`, `e` | `high`, `c & 7` |
| literal, high | `first`, `hi(p)`, `hi(r)` | `first`, `r` |
| literal, low | `first`, `hi(r)`, `high` | `first`, `r`, `high` |

- `m` is whether the length byte is for a match, and `k` is the high half of
  its command.
- `l` is bits 4 and 5 of the command that the offset belongs to, and `e` is a
  class for its bits 0 to 3: 0 to 5 are classes of their own, 6 to 13 are class
  6, and 14 and 15 are class 7.
- `first` is whether the literal is the first of its run.
- `p` is the last byte of the output if the literal is the first of its run, and
  else the one before that. `r` is the one at the most recent offset, as for
  delta literals. They are 0 where that is before the block.

## mix body

```
u32        the state
u16 x n    words, up to the end of the body
```

Every byte is predicted from eight contexts at once. The model learns as it goes
and mixes what they say with weights that it learns, too. Before the first byte of
a block it is what it becomes by going through the dictionary in the same way, from
its first byte on. A decoder can do that once and keep the result.

**Halves.** A byte is coded as two halves, the high one first. The model gives each
of the 16 symbols `s` of a half a count `of[s]`, at least 1, and all counts add up
to 2^15. `f[s]` is the sum of those before `s`. To read a half from the state `x`,
take `v`, the low 15 bits of `x`, find the `s` with `f[s] <= v < f[s] + of[s]`, and
set `x` to `of[s] * (x >> 15) + v - f[s]`. If that is below 2^16, shift it up 16
bits and add the next word. The state must be at least 2^16 in the body, and be
exactly 2^16 after the last half, when there must be no words left.

**Contexts.** Each is a number of 32 bits. `H(v)` is the high half of the low 64
bits of `v * 0x9E3779B97F4A7C15`. `B(n)` is a number of 64 bits with the last byte
at the top, the one before it below that, and so on for `n` bytes, and 0 in the
other bits. Bytes before the dictionary are 0.

| `i` | Context | `log` |
|---|---|---:|
| 0 | 0 | 7 |
| 1 | the last byte, `<< 24` | 13 |
| 2, 3, 4, 5 | `H(B(n) + n)`, where `n` is 2, 3, 4, 6 | 14 |
| 6 | `H((word << 32) + 9)` | 14 |
| 7 | `H((like << 32) + 13)` | 14 |

- `word` starts as 0 in front of the dictionary and in front of the block. Before
  each byte it takes in the last byte `b`: if that is an ASCII letter or digit or
  above 127, `word` becomes `(word + (b | 32) + 1) * 0x2F0B4C47`, modulo 2^32, and
  otherwise 0.
- `like` is 0 if there is no match, and else the byte that the match says comes
  next, plus 256, or plus 512 if the match is longer than 7 bytes.

**Matches.** There is no match in front of the dictionary and in front of the block.
Before each byte, a match goes on and gets one byte longer if the last byte was what
it said, and otherwise it ends. There is a table of 2^16 places, all 0 at first.
At each position `p` from 5 on, slot `H(the last five bytes) >> 16` is read and
then set to `p`; the last of the five bytes is at the top of their 40 bits. If there
is no match and the slot had a place other than 0, the bytes before that are compared
with those before `p`, backwards, up to 32. If 4 or more agree, they are the length
of a match, and it says that what comes next is what came at that place.

**Rows.** Each context has a table of `1 << log` rows. A row is a tag and a count of
use of 8 bits each, and 15 signed numbers `q[1]` to `q[15]` of 16 bits. All are 0 at
first. `q[0]` is always 0. For a half, `k` is 0 for a high one, and for a low one the
high one plus 1. For contexts `c` 0 and 1 the row is number `(c >> (32 - log)) ^ k`
and its tag should be `(c + 37 * k) & 255`. For the others the row is number
`(c >> (32 - log)) ^ ((29 * k) & 127)` and the tag `((c >> (24 - log)) + 37 * k) &
255`. If the tag is another one, the row counts as new: all `q` and the count of
use are 0.

**Mixing.** There are eight sets of eight weights, all 2^13 at first. The set is
number `2 * m` for a high half and `2 * m + 1` for a low one, where `m` is 0 without
a match, 1 if it is shorter than 16, 2 if it is shorter than 32, and else 3. In what
follows, `times(a, b)` is `(a * b + 2^14) >> 15`, shifts round down, and sums marked
with `+|` stop at -2^15 and 2^15 - 1. With `w[i]` the weights of the set and
`t[i] = times(q_i[s], w[i])`, the sum for a symbol is

`x[s] = ((t[0] +| t[1]) +| (t[2] +| t[3])) +| ((t[4] +| t[5]) +| (t[6] +| t[7]))`

With `most` the largest of these, and `E0` and `E1` the two lists `EXP` in
`src/mix.rs`, which are `exp(-i)` and `exp(-i / 16)` out of 65,535:

```
d     = min(min(most - x[s], 2^15 - 1) + 16, 2^13 - 1) >> 5
o[s]  = (E0[d >> 4] * E1[d & 15]) >> 16
scale = floor(((2^15 - 16) * 2^16 - 1) / (o[0] + ... + o[15]))
of[s] = ((o[s] * scale) >> 16) + 1
```

`of[15]` is then raised so that all add up to 2^15.

**Learning.** When the half `h` is known, with `of[15]` as it was before it was
raised, `e[s] = ((32767 if s = h, else 0) - of[s]) >> 1`. Each weight becomes
`w[i] +| ((sum over s of e[s] * q_i[s]) + 2^17 >> 18)`, or 0 if that is negative.
Each row gets the tag it should have, a count of use one higher, up to 255, and
`q_i[s] = q_i[s] +| times(e[s] - e[0], r)`, with `r = 409 + floor(20480 / (5 + 4 *
n))` and `n` the count of use before.

## bwt body

A bwt block expands to at most 16,777,214 bytes.

```
u32      length of the text in the low 24 bits; shortest repeat in the others
u32 x K  piece rows, little endian, each in 1..=length of the text
words    coded transform
```

If the shortest repeat is 0, the text is the block. Otherwise it is the block
without its long repeats, see below, and no longer than the block.

The transform is the Burrows-Wheeler transform of the text: the last column
of its sorted rotations, with the suffixes ordered as if the text ended in a
symbol smaller than every byte. The text is cut into K pieces: one below
65,536 bytes, and otherwise 8 pieces of `2 * ceil(length / 16)` bytes, the
last one shorter. Piece row `i` is the row of the rotation that starts at the
piece's first byte, so row 0 is the primary index. A decoder may walk the
pieces side by side.

The transform is coded as a list of runs. Each run is, in order:

1. its byte, as 8 yes/no answers: the bits, high one first;
2. the class of its length, as one answer for each class from 0 on, "is it
   this one?", up to the first yes or class 14;
3. the plain bits of that class, high one first.

| Class | 0 to 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 |
|---|---|---|---|---|---|---|---|---|---|
| Shortest length | 1 to 8 | 9 | 11 | 15 | 23 | 39 | 71 | 135 | 391 |
| Plain bits | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 8 | 15 |

A run longer than 33,158 bytes is cut into several.

The answers are coded as one number with a binary arithmetic coder, in u32
words, high word first. The decoder keeps a `range`, 2^64-1 at first, and
`code`, the first two words. For an answer with the probability `p` of a yes,
out of 2^15, it takes `part = (range >> 15) * p`. The answer is yes if `code`
is below `part`, and then `range` is `part`; otherwise it takes `part` off both.
If `range` is then below 2^32, it shifts both up 32 bits and adds the next word
to `code`. A plain bit has `p` at 2^14. The body ends with the word before the
last that the decoder asked for; that one reads as 0.

The probabilities come from an adaptive model that the decoder mirrors exactly.
Its tables, contexts, update rules and constants are part of the format;
`src/cm.rs` is their definition until the format is frozen. A decoder rejects a
body no longer than raw len / 32768, a run that passes the end of the text, and
a body that is not as long as its answers need.

### Long repeats

The text starts with the first 4 bytes of the block. After that the decoder
keeps a table of 2^17 places in the block, all 0 at first. Before each step it
takes the 4 bytes before its place as a little-endian number, multiplies by
0x9E3779B1 modulo 2^32, and uses the high 17 bits to find an entry. It reads
that entry and puts its place there. Then it takes a byte from the text:

- Any but F2 is the next byte of the block.
- F2 FF stands for the byte F2.
- F2 and a byte `b` below 80 is a copy of `b` plus the shortest repeat bytes
  from the place the entry had.
- F2, `b` from 80 to FE and a byte `c` is a copy of
  `128 + 256 * (b - 128) + c` plus the shortest repeat bytes from there.

A decoder rejects a copy from an entry that was 0 and one that passes the end of
the block, and the block and the text must end together.

## columns body

A block of type 7 was split into columns, which suits logs. It has at most 2^25 raw bytes,
is never filtered, and comes neither in patches nor in frames whose blocks follow each
other. Its body has 19 streams. Each is a varint with its length, and then blocks as in a
frame whose content is the stream and whose largest block is 2^26, without checksums and of
any type but 7. An empty stream has no blocks. Together, the streams are no longer than the
block's raw bytes.

| Stream | Meaning |
|--------|---------|
| 0      | templates: each is a line of text, with its line feed; byte `0x01` in it stands for a variable |
| 1      | times: for each template a varint, how many lines have it, not 0 and no more than there are lines |
| 2      | lines: a byte for each line, how its template is found |
| 3      | template numbers, u16 |
| 4      | codes: a byte for each variable, how it is found |
| 5      | numbers |
| 6-13   | bytes of large numbers, from the lowest to the highest |
| 14     | words: text, each with a line feed |
| 15, 16 | word numbers: u16, and a byte for the bits above |
| 17     | hexadecimal digits, two to a byte, the first in the high bits |
| 18     | lengths: a byte for each word of hexadecimal digits, even and at most 127 |

The raw bytes are lines with a line feed between each two, so there is one more line than
there are line feeds. There are at most 2^16 templates. A variable in a template is a
*slot*. Slots are numbered through all templates. There are at most 1/32 as many as raw
bytes, and at most 1/4 as many variables in all lines. The codes are in the order of slots,
for each as many as its template's times, and for one slot in the order of lines. What
belongs to the codes, in streams 5 to 18, is in the order of the codes. All streams must be
used up exactly.

**Lines.** `a` and `b` are the templates of the line before the last and of the last, or 0.
All products and sums here are taken modulo 2^32. `one = b * 0x9E3779B1`, and
`two = (a * 0x85EBCA77) xor one`. There are two tables with 2^12 templates, all 0 at first,
and the slots for a line are the top 12 bits of `two` in the first and of `one` in the
second. The byte for a line is 0 for the template in the first table, 1 for that in the
second, 2 for the next of stream 3, or 3 for the first that no line had before. Then both
slots get the line's template.

**Variables.** A variable has at most 127 bytes. Both sides keep for each slot:

- `last`: the variable it had in the line before with this template, empty at first
- `number`: what number that is, or -1
- `off`: three numbers, 0 at first

A variable is a number if it has 1 to 19 digits and nothing else, and is less than 2^63.
They also keep `place`, the last number that was the k-th variable of any line, for k
modulo 256, all 0 at first, and `same`, the last number in this line with each length, -1
when a line starts. Last, `after` has 2^18 variables, all empty at first. The slot in it for
a variable comes from the hashes `p` and `q` of the variable before it in the line and of
the one before that, or 0:

```
x = slot * 0x9E3779B185EBCA87 xor (p + q * 2^32)
x = (x xor x >> 31) * 0x9E3779B185EBCA87
the slot is the top 18 bits of x
```

The hash of `n` bytes is this, all modulo 2^64. `first(k)` and `last(k)` are the
first and last `k` bytes as a number:

```
a, b = first(8), last(8)                        if n >= 8
       first(4), last(4)                        if n >= 4
       byte 0 + 256 * byte n/2, byte n-1        otherwise
x = ((a xor n * 2^56) * 0x9E3779B185EBCA87) xor b
the hash is the top 32 bits of (x xor x >> 32) * 0x9E3779B185EBCA87
```

| Code | The variable is |
|------|-----------------|
| 0    | what `after` has |
| 1    | `last` |
| 2    | a number, with zeros in front up to the length of `last` |
| 3    | a number without zeros in front |
| 4    | the word with the next number of streams 15 and 16, from 0 |
| 5    | the next word of stream 14, a new word |
| 6    | a UUID: 32 digits `0-9a-f` from stream 17, with a hyphen after 8, 12, 16 and 20, a new word |
| 7    | as many such digits as the next length says, a new word |

New words are numbered in the order in which lines have them. Codes 2 and 3 need a `last`
that is a number. Their next byte in stream 5 is `v` if it is less than 224. Otherwise
`v` has as many bytes as that is above 223, at most 8, one from each of the streams from 6
on. The difference `d` is `v / 2` if `v` is even and `-(v + 1) / 2` if not, and the number is
one of three guesses plus `d`:

0. `number`
1. `place`
2. `same` for the length of `last`, or `number` if that is -1

The guess is the one with the smallest `off`, and the first of those. Then each `off`
becomes `off - off / 8 + 16 * bits`, where `bits` is how many bits it takes to write how far
its guess was from the number, plus 1.

After every variable, `last` and `number` are set, and if it is a number, `place` and `same`.
After all codes but 1, the variable goes into its slot of `after`.

## Filtered blocks

A block that holds a program can go through a filter before it is coded, which
makes it smaller. Its type is 8 more than that of the coder. Its body starts
with side information for the filter, and the rest is a body of the coder's
type that expands to the filtered block: these streams, one after the other.

| Stream | Unit    | What it holds                                       |
|--------|---------|-----------------------------------------------------|
| wides  | 8 bytes | 64-bit immediates                                   |
| imms   | 4 bytes | 32-bit immediates                                   |
| disps  | 4 bytes | 32-bit displacements from a register                |
| addrs  | 4 bytes | addresses of data                                   |
| calls  | 4 bytes | targets of calls                                    |
| fars   | 4 bytes | targets of jumps that are far from the one before   |
| jumps  | 2 bytes | jumps                                               |
| main   | 1 byte  | all other bytes of the block, in order              |

Units are big-endian: the high bytes repeat most, and like this they are next
to the opcode of the last match rather than inside the unit. The side
information says how long the streams are and where in the block there are code
and tables, which come in runs:

```
varint x 7   units in each stream from wides to jumps
varint       runs
for each run:
    varint   units of 4 KiB between the end of the last run, or the start of
             the block, and this one
    varint   its length in units of 4 KiB << 3 | kind
    varint   code: bytes from the base to the start of the run
             table: bytes from the start of the run to the first record
```

| Kind | What the run holds                 | Bytes in a record |
|------|------------------------------------|-------------------|
| 0    | 32-bit x86 code                    |                   |
| 1    | 64-bit x86 code                    |                   |
| 2    | the same, but not linked yet       |                   |
| 3    | relocations                        | 24                |
| 4    | pairs of numbers                   | 8                 |
| 5    | unwind entries                     | varies            |
| 6    | ARM64 code                         |                   |
| 7    | not valid                          |                   |

A run ends at a multiple of 4 KiB or at the end of the block. The base of code
is in the block, and the first record of a table starts less than one record
into the run, or less than 4 KiB for unwind entries. With `raw` for the block's
raw length, the main stream has
`raw - 8 * wides - 4 * (imms + disps + addrs + calls + jumps)` bytes. A
filtered block has at most `raw` bytes, and no count of units
is above `raw / 5`. The operands, `raw` less the length of the main stream, take
at most `floor(raw / 2)` bytes, and together with 16 bytes for each record of any
one run of relocations at most `floor(raw / 4) * 3`. So a decoder can put the
filtered block at the end of its output, move the operands out of there, and
restore the block in place: what it writes never gets ahead of the main stream.

What is between the runs goes to the main stream as it is. The runs must use up
all streams exactly.

### x86 code

A run of x86 code is taken apart from its first byte on, one instruction after
the other, until fewer than 32 bytes are left. Those go to the main stream as
they are. So do all bytes of an instruction but its 32-bit and 64-bit operands:

- A displacement of 32 bits goes to `disps`, or to `addrs` if there is neither
  a base nor an index (mod 0, r/m 5, without a SIB byte).
- An immediate of 32 bits goes to `imms`, one of 64 bits to `wides`.
- The operand of E8 goes to `calls`, those of E9 and 0F 80 to 0F 8F to `fars`
  and `jumps`.

Calls, jumps and, in kind 1, addresses of data are stored in the code as
distances from the end of the instruction. The streams have them plus that end,
counted from the base of the run, modulo 2^32. The encoder puts the base at the
start of the program that the code belongs to, so that copies of a program in
an archive look the same. In code that is not linked, only the jumps are
changed, as calls and addresses are still 0.

Each jump has a unit in `jumps`, which counts from the last target, 0 at the
start of the block: `target - last + 0x7F80` modulo 2^32, if that is below
0xFF00. Otherwise the target is in `fars`, and the unit is 0xFFFF if the
distance in the code fits in 16 bits, signed, and else 0xFFFE. After 0xFFFE,
`last` stays what it was: it follows the jumps within a function, not those out
of it. A decoder takes any unit from 0xFF00 on for one of these two, by its
lowest bit.

If `jumps` is empty, `fars` has the targets of all jumps. An encoder does that
where most jumps are far and the filtered block would be longer than the block.

### Lengths of x86 instructions

These rules are simpler than those of a processor, which costs a little
compression where they are wrong, and nothing else.

A prefix (26 2E 36 3E 64 65 66 67 F0 F2 F3) is an instruction of its own. In
64-bit code, 40 to 4F and the opcode after it are one instruction. That opcode
may be any byte, but only stands for itself if it is one of 40 to 4F or a
prefix. After the opcode come, by the opcode:

```
ModRM           00-3F if the low three bits are 0 to 3; 63 84-8F D0-D3 D8-DF
                FE FF
ModRM, imm8     6B 80 83 C0 C1 C6; 82 in 32-bit code
ModRM, imm32    69 81 C7
ModRM, ...      F6, with an imm8 if bits 4 and 5 of ModRM are 0
                F7, with an imm32 in that case
imm8            00-3F if the low three bits are 4; 6A 70-7F A8 B0-B7 CD E0-E7
                EB; D4 D5 in 32-bit code
imm32           00-3F if the low three bits are 5; 68 A9 B8-BF
imm64           B8-BF after 48 to 4F
2 bytes         C2 CA
3 bytes         C8
rel32           E8 E9
address         A0-A3: 8 bytes in 64-bit code, which stay, 4 in 32-bit code,
                which go to addrs
6 bytes         9A EA in 32-bit code
nothing         all others

After 0F:
ModRM           all that are not below
ModRM, imm8     0F 70-73 A4 AC BA C2 C4-C6
rel32           80-8F
opcode, ModRM   38, and with an imm8 3A
nothing         04-0C 0E 24-27 30-37 39 3B-3F 77 A0-A2 A8-AA C8-CF
```

C5, C4 and 62 are VEX and EVEX prefixes of 2, 3 and 4 bytes with the opcode
after that. In 32-bit code they are so only if the next byte is C0 or more;
else they have a ModRM byte. The map is 1 for C5, the low five bits of the next
byte for C4 and the low three for 62. In map 1, a ModRM byte follows the
opcode, unless that is 77, and an imm8 where there is one after 0F. A ModRM
byte follows in maps 2, 5 and 6, and an imm8, too, in map 3. In other maps, the
instruction ends before the opcode.

66 right before an opcode that has an imm32 belongs to that instruction and
makes the immediate one of 16 bits, which stays. Before any other opcode, which
includes F7 without an immediate, it is an instruction of one byte.

ModRM is followed by a SIB byte if mod is not 3 and r/m is 4, then by a
displacement: 8 bits if mod is 1, which stay, or 32 bits if mod is 2, if mod is
0 and r/m is 5, or if mod is 0 and the low bits of the SIB byte are 5.

### ARM64 code

A run of ARM64 code stays in one piece in the main stream. From its start on,
each 4 bytes are a little-endian number, `p` bytes after the base. Two kinds
change from distances to addresses:

- BL, a call, has 100101 in the high six bits and a distance in the other 26.
  It gets `floor(p / 4)` more, modulo 2^26.
- ADRP, the page of an address, has 1 in the high bit and 10000 in bits 28 to
  24. Its distance has 21 bits, the low two in bits 30 and 29 and the others in
  bits 23 to 5. It gets `floor(p / 4096)` more, modulo 2^21.

### Tables

A table goes to the main stream, too, and takes as many bytes there. Those
before the first record and after the last whole one stay as they are. All
numbers are little-endian, as in the file, and wrap. What is counted from the
record before is counted from 0 in the first one.

**Relocations** are what 64-bit ELF files have for each address that is only
known when the program is loaded: where it is, what to do there, and with what.
They become three columns of 8-byte numbers: the first of every record less the
one before it, then the second ones, then the third ones.

**Pairs** of 32-bit numbers, both of which grow, are in the index of the unwind
tables. Each number becomes what it is more than that in the pair before.

**Unwind entries** (`.eh_frame` in ELF files) say how to leave each function.
An entry is a size of 4 bytes and that many bytes, and the next one follows at
once. The first one that does not fit in the run ends the table. Those with a
size of 16 or more change, unless the first four bytes after the size are 0.
All places count from the start of the first entry.

| Bytes after the size | What they hold | What they become |
|-------|---------------------------------------|---------------------------|
| 0-3   | `b`, the way back from here to an entry that several share | `t - b`, but `t` if they are `t` |
| 4-7   | the way from here to the function     | the way to it from the end of the last function |
| 8-11  | the size of the function              | stay                      |
| 12    | 4 if an address follows, in entries with a size above 16 | stays |
| 13-16 | in that case, the way from here to the function's exception table | the way to it from the last such table |

`t` is 1 more than the way to here from the entry that the last changed entry
pointed to with its `b`, or from the start of the first entry if none came
before. That entry may be in front of the run, so its place may be below 0. An
entry that did not change has no part in this. Most entries have the same
number there as the one before, and 0 still means the same.

## Blocks that follow each other

With 11, 12, 13 or 14 in bits 2-5 of the descriptor, blocks may refer to the blocks
before them in the frame. This is for messages on one connection, each flushed as a
block of its own. Blocks have at most 2^16 raw bytes then. The number says how far
back they may refer: the reach `R` is 2^16, 2^18, 2^20 or 2^22 bytes.

The text of such a frame is the dictionary followed by the content of all its blocks.
A block that starts at position `p` of the text may refer to the positions from
`p - R` on, as far as there are any, and to what it has itself. A decoder needs to
keep the last `R` bytes.

Only these types are valid, each with 16 more if there is a raw len:

| Type | Block |
|---|---|
| `0` | raw |
| `68` | lz |
| `70` | mix, with the model as the last mix block left it |
| `78` | mix, with a model that starts over |

The body of a mix block may have up to `n + floor(n / 16) + 16` bytes for `n` raw
ones, since the model learns from it even where it saves nothing.

### lz blocks that follow others

Everything is as in other lz bodies with the dictionary, including that the recent
offsets start as 1, 4, 8 in each block, but for the reach and for chunks with flag bit
2 and not bit 1. Those may have 0 to 1023 sequences, use codes that both sides have
learnt, and have this layout:

```
u8       head: bit 0 literals are deltas, bit 1 0, bit 2 1, bit 3 long length
         bytes, bit 4 the block goes on after the chunk, bits 5-6 mode of the
         literals, bit 7 0
if head bit 4:
    u24      bytes of the chunk after this number
varint   sequences
if there are 96 sequences or more:
    u16      bytes of the first symbol stream
bytes    one or two symbol streams
if head bit 3:
    varint   long length bytes, at most eight a sequence
    bytes    long length bytes
if head bit 3 or 4:
    varint   literals, at most 2^18
bytes    literals, up to the end of the chunk
```

Without bit 4 the chunk ends with the body. Where there is no number of literals, they
are all that the matches leave of the block. There must be a literal or a sequence.

**Symbol streams.** These hold the commands, the length bytes for literals, those for
matches, and the offset symbols, each kind with its own learnt code, and each offset
symbol followed by its extra bits. They are forward: the first code is at the top of
the first byte, most significant bit first, and what is left of the last byte is 0
as far as the encoder is concerned and ignored by the decoder. With two streams, the
symbols of each kind take turns, and the first, third and so on are in the first
stream. How many length bytes and offsets there are follows from the commands. Offset
symbols above 191 are not valid. The first stream must end where its length says,
and the second where the next part starts.

**Literals.** Mode 0 is the bytes themselves, mode 1 one byte for all of them, mode 2 a
new code, as in a section, followed by streams, and mode 3 streams coded with the
learnt codes. Streams are as in a section, except that there are 2 from 128 literals on
and 8 from 1024 on, and that with one or two streams the last has no length: it goes on
to the end of the chunk. In mode 3 the code of a literal depends on the one before it in
the same stream: 0 after `a-z`, 1 after `A-Z` and `0-9`, 2 after a space, a tab or a
newline, and 3 after all others and for the first of a stream.

### Learnt codes

There are eight codes, each for all 256 symbols: four for literals, by what is before
them, and those for commands, length bytes of literals, length bytes of matches and
offset symbols. A frame starts with the fixed codes for blocks after the dictionary;
all four kinds of literals have the one for literals, and both kinds of length bytes
the one for length bytes.

Each code has 256 counts. A symbol whose first code has `l` bits starts with
`floor(2^11 / 2^l)`, or 0 where that is 1. `since` is 0 at first.

Every symbol in a symbol stream adds 2 to its count. So does every literal of a chunk
with bit 2, unless they are deltas or in mode 1. Which of the four codes a literal
counts for depends on the one before it in the chunk, whatever stream that is in, and
is 3 for the first of the chunk. Near chunks and chunks with 1024 sequences or more
add nothing.

After the block, for each code, `since` grows by what was added. If it is more than
`floor(total / 4)`, where `total` is the sum of the counts, then:

1. While `total` is 2^15 or more, every count is halved, rounding down.
2. The symbols are sorted by their count, lowest first, ties by symbol value, and given
   the weight `4 * count + 1`.
3. The lengths of a Huffman code for these weights are found, as said below. The first
   symbols get the longest codes, and codes are given out in this order, each the next
   free value, counted in units of its own length. So symbols with codes of one length
   are not in the order of their values, other than in a code that is sent.
4. While `total` is more than 2^14, every count is halved, rounding down.
5. `since` is 0 again.

**Lengths.** The two lightest nodes are joined until there is one. Where a symbol and a
joined node have the same weight, the symbol counts as the lighter one. Joined nodes of the same weight are taken in the order they were
made. This gives a number of codes of each length. Those of more than 11 bits become 11.
Then, as long as the sum of `2^(11 - l)` over all codes is more than 2^11, one code of
the longest length below 11 that there is becomes one bit longer. As long as it is less,
one code of the shortest length `l` whose `2^(11 - l)` is no more than what is missing
becomes one bit shorter.

### mix blocks that follow others

```
u24 or u32  the state
u16 x n     words, up to the end of the body
```

If the body has an odd length, the state has three bytes, and its highest is 0.

The model is the one of [mix bodies](#mix-body). It starts as it is after the dictionary
and then goes on from one mix block to the next. In a block of type 78, the rows and
weights first go back to what they were after the dictionary.

`word` and the match start as 0 in each block. The table of places covers the whole
text, including blocks of other types: from every position `p` in the text from 5 on,
the slot for the five bytes before it is set to `p`. In a block that starts at `b`, a
slot says nothing if its place is before `b - R + 32`.

## Patches

A patch says what a new version of a file is, for who has an old one. It begins like a
frame, with `PAC` and a descriptor whose bits 2-5 are 15 and bit 1 is 0. Then come:

| Field      | Size | Meaning |
|------------|------|---------|
| new size   | 1-10 | varint, the length of the new version |
| old size   | 1-10 | varint, the length of the old one |
| flags      | 1    | bit 0: addresses are [predicted](#predicted-addresses); bit 1: the rest is in blocks that [follow the old version](#the-rest); bit 2: some of those may be mix blocks; bits 3-7: `L` less 16 |
| copies     | 1-   | varint, how many copies there are, at most the new size / 16 |
| places     | ...  | a list |
| edits      | 1-   | varint, how many edits there are |
| runs       | ...  | a list |
| values     | ...  | a list |
| rest       | ...  | blocks with the bytes that are in no copy |
| crc        | 4    | CRC-32C of the new version, if bit 0 of the descriptor is set |

`L` is at most 24 without bit 1 of the flags, and one of 16, 18, 20 and 22 with it.

A list is a varint with its length, which is at most the new size plus 64, and then
blocks as in a frame, each with all that is left of the list or 2^22 bytes, without a
checksum. They are never of the kinds that follow others.

**Places.** A copy is at least 16 bytes of the new version that are nearly the same as
some of the old one. They are in the order of the new version and do not overlap. The
list has three numbers for each copy, all varints: first for all of them how far the copy
starts after the end of the one before, or after the start of the new version. Then for
all of them the length less 16. Then for all of them how far the place in the old version
is from the end of the one that the copy before had, or from 0, as `2d` if that is `d >= 0`
and `-2d - 1` if it is less.

**Edits.** All bytes in copies, in order, are first what the old version has there, or
what is predicted. An edit says that after some bytes that are right, some are not. The
runs have two varints for each: how many bytes are right since the last edit, and how
many are not, less 1. The values have a byte for each of those, to be added modulo 256.
What comes after the last edit is right.

### Predicted addresses

With bit 0 of the flags, some of the four-byte words in copies are not the old ones, but
what they should be if what they point at moved as others did. Both sides learn from what
each word turned out to be after the edits, so the edits have to be applied on the way.
All numbers are taken modulo 2^32, and `|x|` is that of a signed number.

There are four tables. `exact` has 2^18 slots, `near` and `words` have 2^14. Each slot has
a key and a number, and all are 0 at first. The slot for a key is the top bits of `key *
0x9E3779B1`. A slot says something only if it has the key that is asked for. `sure` has
two numbers for each of 2^12 kinds of instruction, and `sureword` one for each value of
the byte `changed`. Those, `changed` and `credit` are 0 at first.

For each copy, with `old` and `new` for where it starts in both and `n` for its length,
`j` goes up from 0 as long as `j + 4 <= n`. `w` is the old word at `old + j`.

1. If `old + j` is a multiple of 4:
   - If a word is waiting, it is [noted](#noting-a-word), and waits no more.
   - If `256 <= |w| < 2^28`: `by` is what `words` has for the key `w >> 14`, or 0. The word
     is trusted if `by` is not 0 and `sureword[changed] > 3`. If it is trusted and
     `credit > 0`, the word is predicted to be `w + by`, it is noted right away, `j` grows by 4
     and this starts over. Otherwise it waits.
   - Else `changed` is shifted left by 1.
2. If `j >= 2`, `a` and `b` are the old bytes at `old + j - 2` and `old + j - 1`. The kind is
   `2^11 + ((b & 0x38) << 5) + a` if `b & 0xC7` is 5, or else `b` if `b` is `E8` or `E9`, or
   if `a` is `0F` and `b & 0xF0` is `80`. If there is a kind, `w` is not 0 and the target `t =
   old + j + 4 + w` is less than the old size and a quarter of it, rounded down:
   - There are two guesses, if the tables have them: `exact` for the key `t` and `near` for
     the key `t >> 10`. Each says how far `t` moved, so the word should be `w` plus that,
     less `new - old`.
   - The word is predicted by the guess whose number in `sure` for the kind is higher, if
     that is more than 0. If they are equal it is `exact`. If neither is, it stays `w`.
   - The number in `sure` of each guess there was changes: if the guess was right, by 4, or
     1 if the word is still `w`; if it was wrong, by -3, or -8 if the word is still `w`. It
     stays within -60 to 60.
   - `is - w + (new - old)` is how far `t` moved, where `is` is what the word is. If its
     `|x| < 2^24`, both tables take it in under those keys.
   - If the prediction was right and the word is not `w`, `credit` falls by 2, but not below
     -40.
   - `j` grows by 4 and this starts over.
3. `j` grows by 1.

After that, a word that is still waiting is noted.

#### Noting a word

`moved` is what the word is now less `w`.

- If `by` is not 0, `sureword[changed]` grows by 3 if `moved` is `by`, or else falls by 1, or
  4 if `moved` is 0. It stays within -60 to 60.
- If the word was trusted, `credit` grows by 2 if `moved` is `by`, or else falls by 1, or 3
  if `moved` is 0. It stays within -40 to 40.
- If `|moved| < 2^24`, `words` takes it in under `w >> 14`, and `changed` is shifted left by
  1, with 1 added if `moved` is not 0. Else `changed` is only shifted.

### The rest

The bytes in no copy are put together in order, and cut into blocks of 2^`L` bytes, or what
is left. Without bit 1 of the flags, these are blocks as in a frame, and each of those
may be shorter.

With bit 1 they are like [blocks that follow each other](#blocks-that-follow-each-other)
with a reach of 2^`L` and 65,536 bytes each, or what is left. But the text has parts of
the old version, too: before each block come those that are around what the block
replaces, and no block holds them. A gap is what is before, between or after the copies. For each
gap that has at least 8 bytes and starts in the block, even if it goes on in the next one:

- `f` is where the copy before the gap ends in the old version, or 0, and `t` is where the
  copy after it starts there, or the old size.
- `m` is the length of the gap. What it replaced is `min(t - f, 4m + 1024)` bytes long if
  `t > f`, and else `m + floor(m / 2)`.
- The part goes from `f - 128` to `f` plus that length plus 128, but not past either end of
  the old version.
- All parts for a block have at most 16 times as many bytes as the block. The one that
  would go beyond ends there, and there are no more after it.

With bit 2 of the flags, the model of mix blocks learns from these parts, too, as it
would from mix blocks with that content. For that, the parts for one block are taken
together and cut into pieces of 65,536 bytes. A block of type 78 makes it start over.
