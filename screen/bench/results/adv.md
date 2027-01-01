| pressa-screen is smaller than | typing | scroll | terminal | switching | dashboard | all bytes | geometric mean |
|---|---:|---:|---:|---:|---:|---:|---:|
| zstd-3 per frame | 124.2x | 55.9x | 33.2x | 8.9x | 43.9x | 34.4x | 39.0x |
| zstd-19 per frame | 92.1x | 40.4x | 22.4x | 6.4x | 34.7x | 26.0x | 28.4x |
| argus today (tiles + RLE + moves) | 9.0x | 11.4x | 108.6x | 41.6x | 4.2x | 27.5x | 18.1x |
| argus today + zstd-3 | 5.1x | 5.9x | 16.6x | 8.4x | 2.7x | 6.4x | 6.5x |
| webp (each frame) | 70.9x | 32.8x | 20.2x | 5.2x | 15.0x | 15.5x | 20.5x |
| h264 lossless rgb (x264 veryslow) | 7.1x | 10.6x | 10.0x | 39.7x | 1.1x | 16.5x | 8.0x |
| h264 crf23 zerolatency (lossy) | 2.2x | 19.0x | 21.3x | 8.2x | 0.3x | 6.9x | 4.7x |
| av1 svt preset10 crf35 screen tools (lossy) | 1.3x | 2.7x | 1.8x | 12.0x | 0.2x | 4.7x | 1.6x |
