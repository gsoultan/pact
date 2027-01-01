#!/usr/bin/env python3
"""Builds results/table.md and results/adv.md from results/*.csv and bench.log."""
import csv, math, re, sys
S = ["typing", "scroll", "terminal", "switching", "dashboard"]
DECODE = {"dashboard": 0.47, "scroll": 0.464, "switching": 0.37, "terminal": 0.637, "typing": 0.41}
rows = {}  # codec -> scenario -> (frames, raw, bytes, enc_ms_total, psnr)
for r in csv.DictReader(open("results/rust.csv")):
    f = int(r["frames"])
    rows.setdefault(r["codec"], {})[r["scenario"]] = (f, int(r["raw_bytes"]), int(r["bytes"]), float(r["enc_ms_frame"]) * f, math.inf)
psnr = {}
for line in open("results/bench.log"):
    m = re.match(r"(\w+) (.*): PSNR (\S+) dB", line)
    if m:
        psnr[(m[2], m[1])] = float(m[3])
for codec, d in rows.items():
    for s, v in d.items():
        if (codec, s) in psnr:
            d[s] = v[:4] + (psnr[(codec, s)],)
raw = {s: rows["pressa-screen"][s][1] for s in S}
frames = {s: rows["pressa-screen"][s][0] for s in S}
for r in csv.reader(open("results/ffmpeg.csv")):
    s, codec, f, b, cpu, p = r
    rows.setdefault(codec, {})[s] = (int(f), raw[s], int(b), (float(cpu) - DECODE[s]) * 1000, float(p))
def ratio(x): return f"{x:,.0f}x"
out = ["| codec | " + " | ".join(S) + " | all | quality | encode ms/frame |", "|---|" + "---:|" * 6 + "---|---:|"]
for codec, d in rows.items():
    if not all(s in d for s in S):
        continue
    ps = [d[s][4] for s in S]
    fin = [p for p in ps if p != math.inf]
    q = "lossless" if not fin else (f"lossy, {min(fin):.1f} dB to {max(fin):.1f} dB PSNR" if len(fin) == 5 else f"lossy pictures ({min(fin):.1f} dB), rest exact")
    total = sum(d[s][1] for s in S) / sum(d[s][2] for s in S)
    ms = sum(d[s][3] for s in S) / sum(frames.values())
    name = f"**{codec}**" if codec == "pressa-screen" else codec
    out.append(f"| {name} | " + " | ".join(ratio(d[s][1] / d[s][2]) for s in S) + f" | {ratio(total)} | {q} | {ms:.1f} |")
open("results/table.md", "w").write("\n".join(out) + "\n")
me = rows["pressa-screen"]
adv = ["| pressa-screen is smaller than | " + " | ".join(S) + " | all bytes | geometric mean |", "|---|" + "---:|" * 7]
for codec in ["zstd-3 per frame", "zstd-19 per frame", "argus today (tiles + RLE + moves)", "argus today + zstd-3", "webp (each frame)",
              "h264 lossless rgb (x264 veryslow)", "h264 crf23 zerolatency (lossy)", "av1 svt preset10 crf35 screen tools (lossy)"]:
    d = rows[codec]
    xs = [d[s][2] / me[s][2] for s in S]
    tot = sum(d[s][2] for s in S) / sum(me[s][2] for s in S)
    gm = math.exp(sum(map(math.log, xs)) / len(xs))
    adv.append(f"| {codec} | " + " | ".join(f"{x:.1f}x" for x in xs) + f" | {tot:.1f}x | {gm:.1f}x |")
open("results/adv.md", "w").write("\n".join(adv) + "\n")
