| codec | typing | scroll | terminal | switching | dashboard | all | quality | encode ms/frame |
|---|---:|---:|---:|---:|---:|---:|---|---:|
| **pact-screen** | 9,558x | 2,859x | 3,183x | 623x | 445x | 1,273x | lossless | 4.5 |
| pact-screen fast | 6,593x | 1,981x | 1,893x | 312x | 304x | 764x | lossless | 1.7 |
| pact-screen no cache | 9,549x | 2,867x | 2,506x | 242x | 439x | 808x | lossless | 6.3 |
| pact-screen pictures q85 | 9,558x | 2,859x | 3,183x | 623x | 626x | 1,454x | lossy pictures (51.1 dB), rest exact | 5.7 |
| pact-screen pictures q70 | 9,558x | 2,859x | 3,183x | 623x | 639x | 1,464x | lossy pictures (48.5 dB), rest exact | 5.1 |
| pact-screen pictures q85 then exact after 10 still frames | 9,558x | 2,859x | 3,183x | 623x | 428x | 1,252x | lossy pictures (57.1 dB), rest exact | 5.4 |
| argus today (tiles + RLE + moves) | 1,061x | 251x | 30x | 15x | 107x | 46x | lossless | 15.7 |
| argus today + zstd-3 | 1,870x | 486x | 192x | 74x | 162x | 200x | lossless | 16.4 |
| zstd-1 per frame | 61x | 41x | 40x | 45x | 9x | 28x | lossless | 2.9 |
| zstd-3 per frame | 77x | 51x | 96x | 70x | 10x | 37x | lossless | 3.5 |
| zstd-19 per frame | 104x | 71x | 142x | 98x | 13x | 49x | lossless | 304.2 |
| lz4 per frame | 31x | 20x | 12x | 18x | 7x | 15x | lossless | 3.4 |
| pact-3 per frame | 73x | 49x | 84x | 66x | 10x | 36x | lossless | 4.3 |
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
