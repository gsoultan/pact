// Records screen-like 1080p sessions as PNG frames, for the pressa-screen
// benchmark. Needs Node and Playwright with Chromium.
//
//   node corpus.js OUT_DIR CODE_FILE MARKDOWN_FILE
//
// Each scenario is a folder of frames, 000.png, 001.png, ..., captured the
// way a screen-sharing agent sees the screen: one frame per visible change.

const { chromium } = require('playwright');
const fs = require('fs');
const path = require('path');

const [outDir, codeFile, mdFile] = process.argv.slice(2);
if (!outDir || !codeFile || !mdFile) {
  console.error('usage: node corpus.js OUT_DIR CODE_FILE MARKDOWN_FILE');
  process.exit(2);
}
const code = fs.readFileSync(codeFile, 'utf8');
const md = fs.readFileSync(mdFile, 'utf8');

const esc = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

const editorHtml = `<!doctype html><html><head><style>
body{margin:0;background:#1e1f22;color:#bcbec4;font:14px/20px "DejaVu Sans Mono",monospace;display:flex;height:100vh;overflow:hidden}
#side{width:260px;background:#2b2d30;color:#a9b7c6;font:13px/24px "DejaVu Sans",sans-serif;padding:8px 12px;box-sizing:border-box}
#side div.on{background:#43454a;border-radius:4px}
#main{flex:1;display:flex;flex-direction:column}
#tabs{height:36px;background:#2b2d30;display:flex;font:13px "DejaVu Sans",sans-serif}
#tabs span{padding:10px 18px}#tabs span.on{background:#1e1f22;border-bottom:2px solid #3574f0}
#ed{flex:1;display:flex;overflow:hidden}
#gut{width:56px;text-align:right;padding-right:12px;color:#4b5059;white-space:pre}
#src{white-space:pre;flex:1}
.k{color:#cf8e6d}.s{color:#6aab73}.c{color:#7a7e85;font-style:italic}.n{color:#2aacb8}
#cur{display:inline-block;width:2px;height:18px;background:#ced0d6;vertical-align:-4px}
#status{height:26px;background:#2b2d30;font:12px/26px "DejaVu Sans",sans-serif;padding:0 12px;color:#8c8f94}
</style></head><body>
<div id="side">${['src', '  bin', '  bitio.rs', '  fse.rs', '  huff.rs', '  lib.rs', '  lz.rs', '  varint.rs', 'Cargo.toml', 'README.md']
    .map((f) => `<div class="${f.includes('lz.rs') ? 'on' : ''}">${f.replace(/ /g, '&nbsp;')}</div>`).join('')}</div>
<div id="main"><div id="tabs"><span>lib.rs</span><span class="on">lz.rs</span><span>fse.rs</span></div>
<div id="ed"><div id="gut"></div><div id="src"></div></div>
<div id="status">Rust &nbsp; UTF-8 &nbsp; LF &nbsp; <span id="pos"></span></div></div>
<script>
const hl = (l) => {
  const e = l.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');
  if (/^\\s*\\/\\//.test(l)) return '<span class="c">'+e+'</span>';
  return e.replace(/\\b(fn|let|mut|pub|use|const|struct|impl|for|in|if|else|return|while|match|self|Self|u8|u16|u32|u64|usize|i32)\\b/g,'<span class="k">$1</span>')
          .replace(/\\b(\\d+)\\b/g,'<span class="n">$1</span>');
};
window.show = (text, top) => {
  const lines = text.split('\\n');
  const vis = lines.slice(top, top + 52);
  document.getElementById('gut').textContent = vis.map((_, i) => top + i + 1).join('\\n');
  document.getElementById('src').innerHTML = vis.map(hl).join('\\n') + '<span id="cur"></span>';
  document.getElementById('pos').textContent = lines.length + ':' + (lines[lines.length-1].length+1);
};
</script></body></html>`;

const mdToHtml = (src) => {
  const out = [];
  let inCode = false;
  for (const line of src.split('\n')) {
    if (line.startsWith('```')) { out.push(inCode ? '</pre>' : '<pre>'); inCode = !inCode; continue; }
    if (inCode) { out.push(esc(line)); continue; }
    const h = line.match(/^(#{1,4}) (.*)/);
    if (h) { out.push(`<h${h[1].length}>${esc(h[2])}</h${h[1].length}>`); continue; }
    if (line.startsWith('|')) { out.push(`<div class="row">${esc(line)}</div>`); continue; }
    if (line.trim() === '') { out.push('<br>'); continue; }
    out.push(`<p>${esc(line).replace(/\*\*(.+?)\*\*/g, '<b>$1</b>').replace(/`(.+?)`/g, '<code>$1</code>')}</p>`);
  }
  return out.join('\n');
};

const docsHtml = `<!doctype html><html><head><style>
body{margin:0;font:16px/1.5 "DejaVu Sans",sans-serif;color:#1f2328;background:#fff}
#top{position:fixed;top:0;left:0;right:0;height:56px;background:#f6f8fa;border-bottom:1px solid #d1d9e0;display:flex;align-items:center;padding:0 24px;gap:24px;font-weight:600}
#top i{width:32px;height:32px;border-radius:50%;background:#24292f;display:inline-block}
#toc{position:fixed;top:57px;left:0;width:280px;bottom:0;border-right:1px solid #d1d9e0;padding:16px;box-sizing:border-box;font-size:14px;color:#59636e;background:#fff}
#doc{margin:72px 0 0 320px;width:900px}
pre{background:#f6f8fa;padding:12px;border-radius:6px;font:13px/1.45 "DejaVu Sans Mono",monospace;overflow:hidden}
code{background:#eff1f3;padding:1px 4px;border-radius:4px;font:14px "DejaVu Sans Mono",monospace}
p{margin:0}h1,h2{border-bottom:1px solid #d1d9e0;padding-bottom:6px}
.row{font:13px "DejaVu Sans Mono",monospace;white-space:pre;color:#333}
</style></head><body><div id="top"><i></i>argus / README.md<span style="margin-left:auto;color:#59636e">Code &nbsp; Issues &nbsp; Pull requests</span></div>
<div id="toc">${(md.match(/^## .*/gm) || []).map((h) => `<div>${esc(h.slice(3))}</div>`).join('')}</div>
<div id="doc">${mdToHtml(md)}</div></body></html>`;

const termHtml = `<!doctype html><html><head><style>
body{margin:0;background:#0c0c0c;color:#cccccc;font:15px/19px "DejaVu Sans Mono",monospace;height:100vh;overflow:hidden}
#bar{height:30px;background:#2d2d2d;color:#ddd;font:13px/30px "DejaVu Sans",sans-serif;padding-left:12px}
#t{white-space:pre;padding:4px 8px;position:absolute;bottom:0;left:0;right:0}
.g{color:#16c60c}.y{color:#f9f1a5}.r{color:#e74856}.b{color:#3b78ff}
</style></head><body><div id="bar">ops@build-01: ~/pact</div><div id="t"></div>
<script>
let lines = [];
window.push = (ls) => { lines = lines.concat(ls).slice(-60); document.getElementById('t').innerHTML = lines.join('\\n'); };
</script></body></html>`;

const dashHtml = `<!doctype html><html><head><style>
body{margin:0;background:#f4f5f7;font:14px "DejaVu Sans",sans-serif;color:#172b4d}
#nav{height:60px;background:#0b1f44;color:#fff;font:600 18px/60px "DejaVu Sans",sans-serif;padding-left:24px}
#grid{display:grid;grid-template-columns:repeat(4,1fr);gap:16px;padding:16px}
.card{background:#fff;border-radius:8px;box-shadow:0 1px 3px rgba(0,0,0,.15);padding:16px}
.big{font:700 32px "DejaVu Sans",sans-serif}
canvas{width:100%;display:block}
</style></head><body><div id="nav">Fleet overview</div><div id="grid">
<div class="card"><div>Sessions</div><div class="big" id="n1">0</div></div>
<div class="card"><div>Hosts online</div><div class="big" id="n2">0</div></div>
<div class="card"><div>Bytes recorded</div><div class="big" id="n3">0</div></div>
<div class="card"><div>Clock</div><div class="big" id="n4">0</div></div>
<div class="card" style="grid-column:span 2"><canvas id="chart" width="880" height="380"></canvas></div>
<div class="card" style="grid-column:span 2"><canvas id="photo" width="880" height="380"></canvas></div>
<div class="card" style="grid-column:span 4"><canvas id="bars" width="1840" height="300"></canvas></div>
</div><script>
// A deterministic "photo": smooth value noise with a vignette, so it has the
// gradients and texture a picture on screen has.
let seed = 7; const rnd = () => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff;
const ph = document.getElementById('photo').getContext('2d');
const W = 880, H = 380, img = ph.createImageData(W, H);
const g = []; for (let i = 0; i < 64 * 64; i++) g.push(rnd());
const nz = (x, y) => { const xi = Math.floor(x), yi = Math.floor(y), fx = x - xi, fy = y - yi;
  const a = g[(yi & 63) * 64 + (xi & 63)], b = g[(yi & 63) * 64 + ((xi + 1) & 63)], c = g[((yi + 1) & 63) * 64 + (xi & 63)], d = g[((yi + 1) & 63) * 64 + ((xi + 1) & 63)];
  const sx = fx * fx * (3 - 2 * fx), sy = fy * fy * (3 - 2 * fy); return a + (b - a) * sx + (c - a) * sy + (a - b - c + d) * sx * sy; };
for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
  let v = 0, f = 1 / 64, amp = 1; for (let o = 0; o < 5; o++) { v += nz(x * f, y * f) * amp; f *= 2; amp /= 2; }
  v /= 1.9; const vig = 1 - 0.6 * (((x - W / 2) / W) ** 2 + ((y - H / 2) / H) ** 2) * 2;
  const i = (y * W + x) * 4; img.data[i] = 255 * v * vig * 0.9; img.data[i + 1] = 255 * (0.3 + 0.6 * v) * vig; img.data[i + 2] = 255 * (1 - v) * vig * 0.8; img.data[i + 3] = 255; }
ph.putImageData(img, 0, 0);
window.tick = (t) => {
  document.getElementById('n1').textContent = (1200 + t * 3).toLocaleString('en');
  document.getElementById('n2').textContent = 340 + (t % 7);
  document.getElementById('n3').textContent = (88.4 + t * 0.07).toFixed(2) + ' GB';
  document.getElementById('n4').textContent = '10:' + String(12 + Math.floor(t / 60)).padStart(2, '0') + ':' + String(t % 60).padStart(2, '0');
  const c = document.getElementById('chart').getContext('2d'); c.clearRect(0, 0, 880, 380);
  c.strokeStyle = '#dfe1e6'; for (let y = 40; y < 380; y += 60) { c.beginPath(); c.moveTo(0, y); c.lineTo(880, y); c.stroke(); }
  c.strokeStyle = '#0065ff'; c.lineWidth = 2.5; c.beginPath();
  for (let x = 0; x <= 880; x += 8) { const v = 190 + 80 * Math.sin((x + t * 8) / 70) + 30 * Math.sin((x + t * 8) / 23); x ? c.lineTo(x, v) : c.moveTo(x, v); } c.stroke();
  const b = document.getElementById('bars').getContext('2d'); b.clearRect(0, 0, 1840, 300);
  for (let i = 0; i < 46; i++) { const h = 40 + 200 * Math.abs(Math.sin(i * 0.7 + (i === t % 46 ? 0.4 : 0))); b.fillStyle = i % 3 ? '#36b37e' : '#ff8b00'; b.fillRect(i * 40 + 6, 280 - h, 28, h); }
};
</script></body></html>`;

const logLine = (i) => {
  const kinds = [
    ['g', '   Compiling'], ['g', '    Finished'], ['y', 'warning:'], ['b', '     Running'], ['r', 'error[E0308]:'],
  ];
  const [cls, word] = kinds[(i * 7) % 5 === 4 && i % 3 ? 3 : (i * 7) % 5];
  return `<span class="${cls}">${word}</span> pact-screen v0.1.0 (step ${i}) target/release/deps/frame_${(i * 2654435761 % 100000).toString(16)}.rlib in ${(i % 97) / 10}s`;
};

(async () => {
  const browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1920, height: 1080 }, deviceScaleFactor: 1 });
  const shoot = async (dir, i) => {
    fs.mkdirSync(path.join(outDir, dir), { recursive: true });
    await page.screenshot({ path: path.join(outDir, dir, String(i).padStart(3, '0') + '.png') });
  };

  // Typing: a few characters a frame at the end of a source file.
  await page.setContent(editorHtml);
  const head = code.split('\n').slice(0, 40).join('\n') + '\n';
  const typed = '    // Find the longest match before the cursor and emit it.\n    let best = finder.longest(src, pos, &mut self.chains);\n    if best.len >= MIN_MATCH { out.push_match(best); }\n';
  for (let i = 0; i < 60; i++) {
    await page.evaluate(([t, top]) => window.show(t, top), [head + typed.slice(0, i * 3), 0]);
    await shoot('typing', i);
  }

  // Scrolling a document: 48 pixels a step, not a multiple of the tile.
  await page.setContent(docsHtml);
  for (let i = 0; i < 60; i++) {
    await page.evaluate((y) => window.scrollTo(0, y), 400 + i * 48);
    await shoot('scroll', i);
  }

  // A terminal: one to three lines of build output a frame, scrolling up.
  await page.setContent(termHtml);
  let n = 0;
  for (let i = 0; i < 60; i++) {
    const add = [];
    for (let k = 0; k < 1 + (i % 3); k++) add.push(logLine(n++));
    await page.evaluate((ls) => window.push(ls), i === 0 ? Array.from({ length: 55 }, (_, k) => logLine(1000 + k)) : add);
    await shoot('terminal', i);
  }

  // A dashboard: a picture, live charts and counters.
  await page.setContent(dashHtml);
  for (let i = 0; i < 40; i++) {
    await page.evaluate((t) => window.tick(t), i);
    await shoot('dashboard', i);
  }

  // Switching between windows: each comes back as it was left, with a small
  // change, the way alt-tab between an editor, a browser and a terminal does.
  const views = [
    async (k) => { await page.setContent(editorHtml); await page.evaluate(([t]) => window.show(t, 0), [head + typed.slice(0, 30 + k)]); },
    async (k) => { await page.setContent(docsHtml); await page.evaluate((y) => window.scrollTo(0, y), 1600 + (k % 2) * 0); },
    async (k) => { await page.setContent(termHtml); await page.evaluate((ls) => window.push(ls), Array.from({ length: 55 + k }, (_, j) => logLine(2000 + j))); },
  ];
  for (let i = 0; i < 45; i++) {
    await views[i % 3](Math.floor(i / 3));
    await shoot('switching', i);
  }

  await browser.close();
})();
