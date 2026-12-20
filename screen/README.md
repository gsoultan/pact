# pact-screen

Compression for screen sharing, made for Argus. Each captured frame
becomes one packet at once, with no lookahead and no buffering, and the
viewer gets back exactly the pixels that were on the screen: text stays as
sharp as it was, nothing is smoothed, and a recording shows what was there.
Photos and video on the screen can optionally be sent lossily, while text
stays exact.

On five recorded full HD sessions it sends **34 times fewer bytes than zstd
level 3** on the same frames (39 times by geometric mean), **6 times fewer
than what Argus sends for exact pixels today** even after zstd, fewer than
every lossless image and video codec tried on every session, 4.7 times
fewer than SVT-AV1's lossy screen-content mode while staying lossless, and
1,264 times fewer than the raw pixels, encoding a frame in 11.5 ms on one
core on average. Once warmed up it allocates nothing, and it has no `unsafe`
code.

```rust
use pact_screen::{Decoder, Encoder, EncoderConfig, Frame, PixelFormat};

let mut enc = Encoder::new(EncoderConfig::default());
let mut packet = Vec::with_capacity(pact_screen::max_packet_len(w, h));
// For each capture (BGRX, as DXGI, X11 and ScreenCaptureKit give it):
let frame = Frame::new(&pixels, w, h, stride, PixelFormat::Bgrx);
enc.encode(&frame, &mut packet)?; // send `packet`

let mut dec = Decoder::new();
dec.decode(&packet)?;
let rgba = dec.pixels(); // ready for a canvas; dec.changed_tiles() says what moved
```

## How

The screen is cut into 64-pixel tiles. For each tile the encoder sends the
cheapest of:

1. **Nothing**, when the viewer already shows it. Changes are found by
   128-bit keyed hashes of every 64-pixel row segment, so the encoder holds
   no copy of the screen (about 1 MB of hashes for full HD). When the capture
   reports dirty rectangles (Desktop Duplication, X Damage), pass them in
   `Frame::dirty` and only those tiles are hashed.
2. **A copy from where it was before a scroll**: changed rows are looked up
   among the previous frame's rows of the same column, and a tile whose rows
   all match at one shift is sent as that shift, one or two bits.
3. **A cache hit**, when the viewer was sent this exact tile before, anywhere
   on the screen, and still has it: a window coming back after alt-tab costs
   about a hundred bytes instead of a hundred kilobytes. The viewer keeps the
   last 2048 tiles (32 MB; configurable down to none).
4. **Its pixels**, coded losslessly by an adaptive binary range coder. Each
   pixel is checked against a few guesses: its neighbours, and the pixel that
   followed the same neighbourhood the last time it was seen, anywhere in any
   earlier tile or frame, which is how the coder learns a font's glyphs and a
   toolbar's icons. A pixel that is none of those is looked up in a colour
   cache that remembers the anti-aliased shades of text, and only then coded
   as a prediction residual. A tile never costs more than its raw pixels plus
   a few bytes.

   A changed tile is also predicted from what the viewer showed there
   before, and, when its content moved (a chart sliding sideways, a window
   dragged, a terminal scrolling by a line), from where it moved from: the
   encoder searches up to 128 pixels each way for the shift that explains the
   tile's changed pixels and sends that vector with the tile.

   A tile that looks like a photo (most pixels unlike their neighbours,
   hundreds of colours) skips the guessing, which cannot help it, and has
   every pixel coded as a residual from its neighbours: still exact, a
   seventh smaller on photos, and faster.
5. **A picture**, only when `EncoderConfig::picture_quality` is set: a tile
   that looks like a photo or video (most pixels unlike their neighbours,
   hundreds of colours) is sent as 8x8 DCT blocks in YCbCr 4:2:0, like a JPEG
   at that quality. Text, icons and lines never are. With
   `sharpen_after`, a picture that has held still that many frames is sent
   again exactly.

All the learning carries over from packet to packet until the next key
packet, so the hundredth frame of a session is cheaper than the first. The
packet format is described in `src/lib.rs`.

## Benchmark

Five sessions recorded at 1920x1080 in Chromium (`bench/corpus.js`):
typing in a code editor, scrolling a document 48 pixels at a time,
build output scrolling in a terminal, switching between those three windows,
and a dashboard with a picture, live charts and counters. 265 frames.
Every codec gets the same frames in the same order. Ratios are against the
raw 24-bit pixels; higher is better. Encode time is CPU time per frame on one
core of the benchmark machine (ffmpeg codecs: total CPU across their threads,
less the time to read the PNG frames).

| codec | typing | scroll | terminal | switching | dashboard | all | quality | encode ms/frame |
|---|---:|---:|---:|---:|---:|---:|---|---:|
| **pact-screen** | 9,502x | 2,812x | 3,276x | 612x | 444x | 1,264x | lossless | 11.5 |
| pact-screen no cache | 9,467x | 2,797x | 2,506x | 234x | 437x | 790x | lossless | 17.4 |
| pact-screen pictures q85 | 9,502x | 2,812x | 3,276x | 612x | 623x | 1,443x | lossy pictures (51.1 dB), rest exact | 11.1 |
| pact-screen pictures q70 | 9,502x | 2,812x | 3,276x | 612x | 636x | 1,453x | lossy pictures (48.5 dB), rest exact | 12.1 |
| pact-screen pictures q85 then exact after 10 still frames | 9,502x | 2,812x | 3,276x | 612x | 427x | 1,243x | lossy pictures (57.1 dB), rest exact | 12.3 |
| argus today (tiles + RLE + moves) | 1,061x | 251x | 30x | 15x | 107x | 46x | lossless | 15.2 |
| argus today + zstd-3 | 1,870x | 486x | 192x | 74x | 162x | 200x | lossless | 15.9 |
| zstd-1 per frame | 61x | 41x | 40x | 45x | 9x | 28x | lossless | 2.9 |
| zstd-3 per frame | 77x | 51x | 96x | 70x | 10x | 37x | lossless | 3.4 |
| zstd-19 per frame | 104x | 71x | 142x | 98x | 13x | 49x | lossless | 288.0 |
| lz4 per frame | 31x | 20x | 12x | 18x | 7x | 15x | lossless | 3.1 |
| pact-3 per frame | 73x | 49x | 84x | 66x | 10x | 36x | lossless | 3.9 |
| zstd-3 on frame XOR previous | 2,846x | 21x | 50x | 25x | 127x | 42x | lossless | 3.8 |
| png (each frame) | 43x | 26x | 16x | 24x | 10x | 20x | lossless | 41.0 |
| qoi (each frame) | 33x | 17x | 10x | 16x | 11x | 15x | lossless | 16.6 |
| webp (each frame) | 135x | 87x | 158x | 120x | 30x | 82x | lossless | 159.3 |
| zmbv (DOSBox screen codec) | 803x | 25x | 20x | 17x | 120x | 31x | lossless | 1171.6 |
| h264 lossless rgb (x264 ultrafast) | 401x | 16x | 12x | 7x | 159x | 17x | lossless | 14.5 |
| h264 lossless rgb (x264 veryslow) | 1,348x | 269x | 319x | 16x | 394x | 77x | lossless | 135.1 |
| vp9 lossless (realtime) | 243x | 8x | 12x | 9x | 83x | 15x | lossless | 92.8 |
| ffv1 | 43x | 21x | 18x | 23x | 23x | 23x | lossless | 48.4 |
| h264 crf23 zerolatency (lossy) | 4,290x | 151x | 150x | 76x | 1,389x | 185x | lossy, 32.5 dB to 44.1 dB PSNR | 26.4 |
| h264 crf18 444 zerolatency (lossy) | 3,437x | 109x | 100x | 54x | 998x | 130x | lossy, 37.4 dB to 48.0 dB PSNR | 33.6 |
| h265 crf28 ultrafast (lossy) | 2,274x | 72x | 163x | 81x | 1,081x | 146x | lossy, 29.1 dB to 42.5 dB PSNR | 72.1 |
| vp9 realtime crf32 (lossy) | 3,786x | 58x | 67x | 45x | 1,261x | 89x | lossy, 35.3 dB to 44.8 dB PSNR | 39.9 |
| av1 svt preset10 crf35 screen tools (lossy) | 7,360x | 1,074x | 1,799x | 52x | 2,935x | 270x | lossy, 35.6 dB to 49.2 dB PSNR | 104.7 |

| pact-screen is smaller than | typing | scroll | terminal | switching | dashboard | all bytes | geometric mean |
|---|---:|---:|---:|---:|---:|---:|---:|
| zstd-3 per frame | 123.5x | 55.0x | 34.1x | 8.8x | 43.7x | 34.2x | 38.9x |
| zstd-19 per frame | 91.6x | 39.7x | 23.1x | 6.3x | 34.5x | 25.9x | 28.3x |
| argus today (tiles + RLE + moves) | 9.0x | 11.2x | 110.6x | 40.9x | 4.2x | 27.2x | 18.0x |
| argus today + zstd-3 | 5.1x | 5.8x | 17.1x | 8.3x | 2.7x | 6.3x | 6.5x |
| webp (each frame) | 70.4x | 32.3x | 20.8x | 5.1x | 14.9x | 15.4x | 20.5x |
| h264 lossless rgb (x264 veryslow) | 7.0x | 10.5x | 10.3x | 39.1x | 1.1x | 16.4x | 8.0x |
| h264 crf23 zerolatency (lossy) | 2.2x | 18.6x | 21.9x | 8.0x | 0.3x | 6.8x | 4.7x |
| av1 svt preset10 crf35 screen tools (lossy) | 1.3x | 2.6x | 1.8x | 11.8x | 0.2x | 4.7x | 1.6x |

What the table says:

- Against **general compressors** on whole frames (zstd, LZ4, pact itself),
  pact-screen is 9 to 124 times smaller depending on the session, and 34
  times smaller overall than zstd level 3, at about three times zstd-3's CPU
  time. The win is smallest when switching windows, where zstd also finds
  the repeated lines of text, and largest when typing, where almost nothing
  changes and pact-screen sends almost nothing.
- Against **what Argus sends today** for exact pixels (changed tiles as RDP
  interleaved RLE, scrolls as moves; modelled generously in the benchmark),
  it is 4.2 to 111 times smaller (27 times overall), and 2.7 to 17 times
  smaller (6 times overall) when Argus's packets are compressed again with
  zstd.
- Against **lossless image and video codecs** (PNG, QOI, WebP, FFV1, ZMBV,
  lossless H.264 and VP9) it is smaller on every session, 15 to 84 times
  smaller overall. The closest is x264's slowest lossless preset on the
  dashboard, 13% larger at ten times the CPU.
- Against **lossy video codecs** set up for real-time screen sharing,
  pact-screen is 7 to 14 times smaller than H.264, H.265 and VP9 overall,
  and 4.7 times smaller than SVT-AV1 with its screen content tools, smaller
  on four of the five sessions, while spending a ninth of AV1's CPU and
  losing nothing: those codecs reach 30 to 49 dB PSNR, which shows as soft
  or smeared text.
- The one session a lossy codec sends in fewer bytes is the **dashboard**
  (a photo, a chart redrawn every frame, counters): AV1 takes 85 KB and
  H.264 179 KB, at 38 and 37 dB. pact-screen takes 561 KB exactly, or 391 KB
  with lossy pictures at quality 70 (48.5 dB, text and chart exact). Those
  bytes buy the quality: SVT-AV1 stays at 38.1 dB on this session however
  many bytes it is given (339 KB at its best setting), because it carries
  colour at half resolution, and x264 with full colour needs 508 KB to
  reach 50 dB and 762 KB to reach 53 dB, more than pact-screen needs for
  the exact pixels.

Decoding takes 0.8 to 15 ms a frame. The worst single frame to encode is the
first (a key packet with every tile): 32 to 73 ms for full HD.

Reproduce:

```sh
cd screen/bench
node corpus.js /tmp/corpus some-source-file.rs some-readme.md
cargo run --release -- /tmp/corpus > results/rust.csv 2> results/bench.log
./ffmpeg.sh /tmp/corpus > results/ffmpeg.csv
python3 tables.py  # results/table.md and results/adv.md
```

## Guarantees and limits

- **Lossless** unless `picture_quality` is set, and then only for picture
  tiles: every benchmark frame is checked pixel by pixel after decoding, and
  `tests/lossy.rs` checks that text stays exact and settled pictures come
  back exact.
- **No allocation** once the first frame of a size is done and the buffer
  passed to `encode` has `max_packet_len` of capacity: `tests/alloc.rs`
  counts every allocation.
- **No panics on any input**: the decoder bounds every size, slot, shift
  and length it reads; `tests/roundtrip.rs` decodes thousands of cut and
  corrupted packets (also with overflow checks on), and `fuzz/` has
  `screen_decode` and `screen_round_trip` targets for cargo-fuzz.
- **No unsafe code** (`#![forbid(unsafe_code)]`), no dependencies.
- **Single-threaded** per stream. Hashing a whole full HD frame without
  dirty rectangles costs about 2.5 ms; that is the floor when nothing
  changes.
- Packets must arrive in order, as on any reliable stream. A key packet
  (`Encoder::request_key`) starts a stream over, for a viewer that joins late
  or a recording being seeked.
- The format is new and may still change.
