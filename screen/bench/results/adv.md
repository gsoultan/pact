| pact-screen is smaller than | typing | scroll | terminal | switching | dashboard | all bytes | geometric mean |
|---|---:|---:|---:|---:|---:|---:|---:|
| zstd-3 per frame | 123.4x | 55.0x | 34.2x | 8.8x | 37.8x | 32.0x | 37.7x |
| zstd-19 per frame | 91.5x | 39.7x | 23.1x | 6.3x | 29.9x | 24.2x | 27.5x |
| argus today (tiles + RLE + moves) | 8.9x | 11.2x | 111.1x | 40.9x | 3.6x | 25.5x | 17.5x |
| argus today + zstd-3 | 5.1x | 5.8x | 17.1x | 8.3x | 2.4x | 5.9x | 6.3x |
| webp (each frame) | 70.4x | 32.3x | 20.8x | 5.1x | 12.9x | 14.5x | 19.9x |
| h264 lossless rgb (x264 veryslow) | 7.0x | 10.5x | 10.3x | 39.1x | 1.0x | 15.3x | 7.8x |
| h264 crf23 zerolatency (lossy) | 2.2x | 18.6x | 21.9x | 8.0x | 0.3x | 6.4x | 4.6x |
| av1 svt preset10 crf35 screen tools (lossy) | 1.3x | 2.6x | 1.8x | 11.8x | 0.1x | 4.4x | 1.6x |
