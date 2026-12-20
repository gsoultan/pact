#!/usr/bin/env bash
# Runs the image and video codecs a screen could also be sent with over the
# same recorded frames, through ffmpeg, and prints one CSV row each:
#   scenario,codec,frames,bytes,cpu_seconds,psnr_db
# psnr is "inf" when the codec is lossless. CPU is ffmpeg's user+system time
# with one thread, so it is comparable with the single-threaded Rust numbers.
#
#   ./ffmpeg.sh CORPUS_DIR [scenario ...]
set -euo pipefail
dir=$1; shift
scen=("$@"); [ ${#scen[@]} -eq 0 ] && scen=($(ls "$dir"))
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT

cpu() { # runs ffmpeg, prints its user+sys seconds
  ffmpeg -nostdin -benchmark -loglevel info -y -threads 1 "$@" 2>&1 >/dev/null |
    sed -n 's/.*utime=\([0-9.]*\)s stime=\([0-9.]*\)s.*/\1 \2/p' | awk '{print $1+$2}'
}
psnr() { # psnr of $1 (any video) against the frames
  ffmpeg -nostdin -i "$1" -framerate 30 -i "$dir/$s/%03d.png" -lavfi "[0:v]format=rgb24,settb=1/30,setpts=N[a];[1:v]format=rgb24,settb=1/30,setpts=N[b];[a][b]psnr" -f null - 2>&1 |
    sed -n 's/.*average:\([^ ]*\).*/\1/p' | tail -1
}

for s in "${scen[@]}"; do
  n=$(ls "$dir/$s"/*.png | wc -l)
  in=(-framerate 30 -i "$dir/$s/%03d.png")
  # Still images, one per frame.
  for c in png qoi webp; do
    mkdir -p "$tmp/img"; rm -f "$tmp/img/"*
    case $c in
      png) t=$(cpu "${in[@]}" -c:v png -pix_fmt rgb24 "$tmp/img/%03d.png") ;;
      qoi) t=$(cpu "${in[@]}" -c:v qoi -pix_fmt rgb24 "$tmp/img/%03d.qoi") ;;
      webp) t=$(cpu "${in[@]}" -c:v libwebp -lossless 1 -compression_level 1 "$tmp/img/%03d.webp") ;;
    esac
    echo "$s,$c (each frame),$n,$(cat "$tmp/img/"* | wc -c),$t,inf"
  done
  # Video, lossless.
  run() { # name, ext, args...
    local name=$1 ext=$2; shift 2
    local t; t=$(cpu "${in[@]}" "$@" "$tmp/out.$ext")
    echo "$s,$name,$n,$(stat -c %s "$tmp/out.$ext"),$t,$(psnr "$tmp/out.$ext")"
  }
  run "zmbv (DOSBox screen codec)" avi -c:v zmbv -pix_fmt bgr0
  run "h264 lossless rgb (x264 ultrafast)" mkv -c:v libx264rgb -qp 0 -preset ultrafast -tune zerolatency
  run "h264 lossless rgb (x264 veryslow)" mkv -c:v libx264rgb -qp 0 -preset veryslow
  run "vp9 lossless (realtime)" webm -c:v libvpx-vp9 -lossless 1 -deadline realtime -cpu-used 8 -pix_fmt gbrp
  run "ffv1" mkv -c:v ffv1 -pix_fmt bgr0
  # Video, lossy, the way screen sharing tools set them up.
  run "h264 crf23 zerolatency (lossy)" mkv -c:v libx264 -crf 23 -preset veryfast -tune zerolatency -pix_fmt yuv420p
  run "h264 crf18 444 zerolatency (lossy)" mkv -c:v libx264 -crf 18 -preset veryfast -tune zerolatency -pix_fmt yuv444p
  run "h265 crf28 ultrafast (lossy)" mkv -c:v libx265 -crf 28 -preset ultrafast -tune zerolatency -pix_fmt yuv420p -x265-params log-level=0
  run "vp9 realtime crf32 (lossy)" webm -c:v libvpx-vp9 -crf 32 -b:v 0 -deadline realtime -cpu-used 8 -pix_fmt yuv420p
  run "av1 svt preset10 crf35 screen tools (lossy)" mkv -c:v libsvtav1 -crf 35 -preset 10 -svtav1-params "scm=1:lp=1" -pix_fmt yuv420p
done
