# pact-screen

Lossless compression for screen sharing, made for Argus. Each captured frame
becomes one packet at once, with no lookahead and no buffering, and the
viewer gets back exactly the pixels that were on the screen: text stays as
sharp as it was, nothing is smoothed, and a recording shows what was there.

On five recorded full HD sessions it sends **27 times fewer bytes than zstd
level 3** on the same frames (31 times by geometric mean), **5 times fewer
than what Argus sends for exact pixels today** even after zstd, and 1,014
times fewer than the raw pixels, encoding a frame in 6.6 ms on one core on
average. Once warmed up it allocates nothing, and it has no `unsafe` code.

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

All the learning carries over from packet to packet until the next key
packet, so the hundredth frame of a session is cheaper than the first. The
packet format is described in `src/lib.rs`.

## Benchmark

Five sessions recorded at 1920x1080 in Chromium (`bench/corpus.js`):
typing in a code editor, scrolling a document 48 pixels at a time,
build output scrolling in a terminal, switching between those three windows,
and a dashboard with a picture, live charts and counters. 285 frames.
Every codec gets the same frames in the same order. Ratios are against the
raw 24-bit pixels; higher is better. Encode time is CPU time per frame on one
core of the benchmark machine (ffmpeg codecs: total CPU across their threads,
less the time to read the PNG frames).

| codec | typing | scroll | terminal | switching | dashboard | all | quality | encode ms/frame |
|---|---:|---:|---:|---:|---:|---:|---|---:|
| **pact-screen** | 8,707x | 2,737x | 1,582x | 524x | 368x | 1,014x | lossless | 6.6 |
| pact-screen no cache | 8,679x | 2,717x | 967x | 243x | 360x | 685x | lossless | 9.8 |
| argus today (tiles + RLE + moves) | 1,061x | 251x | 29x | 15x | 107x | 46x | lossless | 15.8 |
| argus today + zstd-3 | 1,870x | 486x | 192x | 74x | 162x | 200x | lossless | 16.1 |
| zstd-1 per frame | 61x | 41x | 40x | 45x | 9x | 28x | lossless | 3.0 |
| zstd-3 per frame | 77x | 51x | 96x | 70x | 10x | 37x | lossless | 3.5 |
| zstd-19 per frame | 104x | 71x | 142x | 98x | 13x | 49x | lossless | 306.0 |
| lz4 per frame | 31x | 20x | 12x | 18x | 7x | 15x | lossless | 3.5 |
| pact-3 per frame | 73x | 49x | 84x | 66x | 10x | 36x | lossless | 4.4 |
| zstd-3 on frame XOR previous | 2,846x | 21x | 50x | 25x | 127x | 42x | lossless | 4.0 |
| png (each frame) | 43x | 26x | 16x | 24x | 10x | 20x | lossless | 41.0 |
| qoi (each frame) | 33x | 17x | 10x | 16x | 11x | 15x | lossless | 16.6 |
| webp (each frame) | 135x | 87x | 158x | 120x | 30x | 82x | lossless | 159.3 |
| zmbv (DOSBox screen codec) | 803x | 25x | 20x | 17x | 120x | 31x | lossless | 1171.6 |
| ffv1 | 43x | 21x | 18x | 23x | 23x | 23x | lossless | 48.4 |
| h264 lossless rgb (x264 ultrafast) | 401x | 16x | 12x | 7x | 159x | 17x | lossless | 14.5 |
| h264 lossless rgb (x264 veryslow) | 1,348x | 269x | 319x | 16x | 394x | 77x | lossless | 135.1 |
| vp9 lossless (realtime) | 243x | 8x | 12x | 9x | 83x | 15x | lossless | 92.8 |
| h264 crf23 zerolatency (lossy) | 4,290x | 151x | 150x | 76x | 1,389x | 185x | lossy, 32.5 dB to 44.1 dB PSNR | 26.4 |
| h264 crf18 444 zerolatency (lossy) | 3,437x | 109x | 100x | 54x | 998x | 130x | lossy, 37.4 dB to 48.0 dB PSNR | 33.6 |
| h265 crf28 ultrafast (lossy) | 2,274x | 72x | 163x | 81x | 1,081x | 146x | lossy, 29.1 dB to 42.5 dB PSNR | 72.1 |
| vp9 realtime crf32 (lossy) | 3,786x | 58x | 67x | 45x | 1,261x | 89x | lossy, 35.3 dB to 44.8 dB PSNR | 39.9 |
| av1 svt preset10 crf35 screen tools (lossy) | 7,360x | 1,074x | 1,799x | 52x | 2,935x | 270x | lossy, 35.6 dB to 49.2 dB PSNR | 104.7 |
pact-screen against the others, as how many times more bytes they send:

| pact-screen is smaller than | typing | scroll | terminal | switching | dashboard | all bytes | geometric mean |
|---|---:|---:|---:|---:|---:|---:|---:|
| zstd-3 per frame | 113.1x | 53.5x | 16.5x | 7.5x | 36.2x | 27.4x | 30.7x |
| zstd-19 per frame | 83.9x | 38.6x | 11.2x | 5.3x | 28.6x | 20.7x | 22.3x |
| argus today (tiles + RLE + moves) | 8.2x | 10.9x | 54.0x | 35.0x | 3.4x | 21.9x | 14.2x |
| argus today + zstd-3 | 4.7x | 5.6x | 8.3x | 7.1x | 2.3x | 5.1x | 5.1x |
| webp (each frame) | 64.5x | 31.4x | 10.0x | 4.4x | 12.4x | 12.4x | 16.2x |
| h264 lossless rgb (x264 veryslow) | 6.5x | 10.2x | 5.0x | 33.4x | 0.9x | 13.1x | 6.3x |
| h264 crf23 zerolatency (lossy) | 2.0x | 18.1x | 10.6x | 6.9x | 0.3x | 5.5x | 3.7x |
| av1 svt preset10 crf35 screen tools (lossy) | 1.2x | 2.5x | 0.9x | 10.1x | 0.1x | 3.7x | 1.3x |
What the table says:

- Against **general compressors** on whole frames (zstd, LZ4, pact itself),
  pact-screen is 7 to 113 times smaller depending on the session, and 27
  times smaller overall than zstd level 3, at about twice zstd-3's CPU time.
  The win is smallest when switching windows, where zstd also finds the
  repeated lines of text, and largest when typing, where almost nothing
  changes and pact-screen sends almost nothing.
- Against **what Argus sends today** for exact pixels (changed tiles as RDP
  interleaved RLE, scrolls as moves; modelled generously in the benchmark),
  it is 3.4 to 54 times smaller (22 times overall), and 2.3 to 8.3 times
  smaller (5 times overall) when Argus's packets are compressed again with
  zstd.
- Against **lossless image and video codecs** (PNG, QOI, WebP, FFV1, ZMBV,
  lossless H.264 and VP9) it is 12 to 68 times smaller overall. The one
  place one comes close is the dashboard, where x264's slowest lossless preset is
  10% smaller, at fifteen times the CPU.
- Against **lossy video codecs** set up for real-time screen sharing,
  pact-screen is 5 to 11 times smaller than H.264, H.265 and VP9 overall,
  and 3.7 times smaller than SVT-AV1 with its screen content tools (1.3
  times by geometric mean; AV1 wins on the dashboard and nearly ties on the
  terminal), while spending a sixteenth of AV1's CPU and losing nothing: those codecs reach 30 to 49 dB PSNR, which
  shows as soft or smeared text. Where lossy video does win is moving
  pictures: on the dashboard's photo and redrawn charts AV1 is ten times
  smaller. That is why Argus already sends motion as H.264 and settles on
  exact pixels when it stops; pact-screen is meant to replace the exact
  pixels, not the video.

Decoding takes 0.7 to 12 ms a frame. The worst single frame to encode is the
first (a key packet with every tile): 21 to 71 ms for full HD.

Reproduce:

```sh
cd screen/bench
node corpus.js /tmp/corpus some-source-file.rs some-readme.md
cargo run --release -- /tmp/corpus > results/rust.csv
./ffmpeg.sh /tmp/corpus > results/ffmpeg.csv
```

## Guarantees and limits

- **Lossless**: every benchmark frame is checked pixel by pixel after
  decoding.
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
