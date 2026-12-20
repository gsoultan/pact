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
