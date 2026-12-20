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
