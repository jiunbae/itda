// The viewer's ITDA_HP_TRACE timing (web/viewer/viewer.js, viewerTrace) in a real browser: a
// real H.264 key frame through the patched VideoDecoder, a drawn frame, and the 5 s report
// with decode/draw/nextRaf, two decoders paired by their own frames, and flips without a new
// frame not counted. Off without trace=1: VideoDecoder is left alone.
// The real noVNC render path is covered by h264_e2e (ENGINE=webkit scripts/h264-e2e.mjs).
//   PLAYWRIGHT=/path/to/playwright/index.mjs ENGINE=webkit [WEBKIT=/path/to/pw_run.sh] node scripts/viewer-trace-e2e.mjs
// ENGINE=chromium [CHROMIUM=…]: a browser where noVNC's own H.264 check fails skips, with the reason
// (no VideoDecoder, the config refused, or the probe frame not decoding), and fails under
// REQUIRE_H264=1. The check's config is read from the bundle. A PASS says how many checks ran.
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
const root = path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "web", "viewer");
const pw = await import(process.env.PLAYWRIGHT ? pathToFileURL(process.env.PLAYWRIGHT).href : "playwright");
let checks = 0;
const assert = (c, m) => { checks++; if (!c) throw new Error(m); };
const viewer = fs.readFileSync(path.join(root, "viewer.js"), "utf8");
const block = viewer.slice(viewer.indexOf("const viewerTrace = (() => {"), viewer.indexOf("})();", viewer.indexOf("const viewerTrace = (() => {")) + 5);
assert(block.length > 200, "viewerTrace not found in viewer.js");
// noVNC's own H.264 probe frame and config (a 16x16 key frame), as the bundle has them.
const novnc = fs.readFileSync(path.join(root, "novnc.min.js"), "utf8");
const key = novnc.match(/[\w$]+\.decode\("([A-Za-z0-9+/=]+)"\)/)[1]; // (any minified name)
const probeCfg = novnc.match(/\{codec:"(avc1\.[0-9a-f]{6})",codedWidth:(\d+),codedHeight:(\d+),optimizeForLatency:!0\}/);
assert(probeCfg, "noVNC's H.264 check config not found in novnc.min.js");
const cfgOf = { codec: probeCfg[1], codedWidth: +probeCfg[2], codedHeight: +probeCfg[3], optimizeForLatency: true };
// The check's declared size must fit its test frame's level (H.264 Table A-1, max frame size in
// macroblocks): Chrome on macOS fails noVNC's 16x16 level 2.0 frame declared as 1920x1080 and then
// never asks for H.264, which WebKit (where CI runs this) wouldn't show. Static, any browser.
{
  const probe = Buffer.from(key, "base64"), sps = probe.indexOf(Buffer.from([0, 0, 1, 0x67]));
  const level = probe[sps + 6], maxFS = { 9: 99, 10: 99, 11: 396, 12: 396, 13: 396, 20: 396, 21: 792, 22: 1620, 30: 1620, 31: 3600, 32: 5120, 40: 8192, 41: 8192, 42: 8704, 50: 22080, 51: 36864, 52: 36864 }[level];
  const mbs = Math.ceil(cfgOf.codedWidth / 16) * Math.ceil(cfgOf.codedHeight / 16);
  assert(sps >= 0 && maxFS && mbs <= maxFS, `noVNC's H.264 check declares ${cfgOf.codedWidth}x${cfgOf.codedHeight} (${mbs} macroblocks) for a level ${level / 10} test frame (at most ${maxFS}): Chrome on macOS would never ask for H.264`);
}
const engine = process.env.ENGINE || "chromium";
const exe = engine === "chromium" ? process.env.CHROMIUM : process.env.WEBKIT;
const browser = await pw[engine].launch(exe ? { executablePath: exe } : {});
try {
  // (WebCodecs needs a secure context: a loopback page.)
  const server = http.createServer((_, res) => { res.setHeader("Content-Type", "text/html"); res.end("<!doctype html><title>t</title>"); });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const page = await browser.newPage({locale:'ko-KR'});
  await page.goto(`http://127.0.0.1:${server.address().port}/`);
  server.close();
  const run = (trace) => page.evaluate(async ([block, key, trace, cfgOf]) => {
    const Original = window.VideoDecoder;
    const posted = [];
    const TRACE = trace, post = (m) => posted.push(m);
    const viewerTrace = (0, eval)(`(TRACE, post) => { ${block}; return viewerTrace; }`)(TRACE, post);
    const patched = window.VideoDecoder !== Original;
    // A display like noVNC's: frames go to a back buffer, a flip copies it to the screen canvas.
    const mk = () => { const c = document.createElement('canvas'); c.width = 64; c.height = 64; return c; };
    const backbuffer = mk(), screen = mk();
    const display = { _backbuffer: backbuffer, _drawCtx: backbuffer.getContext('2d'), _targetCtx: screen.getContext('2d') };
    viewerTrace.attach({ _display: display });
    const flip = () => display._targetCtx.drawImage(display._backbuffer, 0, 0);
    let frames = 0;
    const decoder = () => new VideoDecoder({ output: (f) => { frames++; display._drawCtx.drawImage(f, 0, 0, 64, 64); f.close(); flip(); }, error: (e) => { throw e; } });
    const data = Uint8Array.from(atob(key), (c) => c.charCodeAt(0));
    const cfg = cfgOf;
    // Two decoders (noVNC keeps one per rectangle): each frame pairs with its own decoder's.
    const a = decoder(), b = decoder();
    a.configure(cfg); b.configure(cfg);
    a.decode(new EncodedVideoChunk({ timestamp: 10, type: "key", data }));
    b.decode(new EncodedVideoChunk({ timestamp: 20, type: "key", data }));
    await Promise.all([a.flush(), b.flush()]);
    // Two access units with one timestamp (noVNC's way within a rectangle): both pair, and
    // only the frame that reaches the screen counts as drawn.
    const c = new VideoDecoder({ output: (f) => { frames++; if (f.timestamp === 40 && ++same === 2) { display._drawCtx.drawImage(f, 0, 0, 64, 64); flip(); } f.close(); }, error: (e) => { throw e; } });
    let same = 0;
    c.configure(cfg);
    c.decode(new EncodedVideoChunk({ timestamp: 40, type: "key", data }));
    c.decode(new EncodedVideoChunk({ timestamp: 40, type: "key", data }));
    await c.flush();
    // A flip with nothing new decoded, and a non-video draw, count as no frame.
    flip();
    display._drawCtx.fillRect(0, 0, 8, 8); flip();
    await new Promise((r) => requestAnimationFrame(() => setTimeout(r, 50)));
    const early = { ...viewerTrace.counts };
    if (trace) {
      // The next frame after 5 s triggers the report.
      await new Promise((r) => setTimeout(r, 5100));
      a.decode(new EncodedVideoChunk({ timestamp: 30, type: "key", data }));
      await a.flush();
    }
    window.VideoDecoder = Original;
    return { patched, frames, posted, early };
  }, [block, key, trace, cfgOf]);
  // noVNC's own check (the same frame and config): where it fails, noVNC doesn't use H.264.
  // null when it decodes, else why not.
  const why = await page.evaluate(async ([key, cfgOf]) => {
    if (!("VideoDecoder" in window)) return "no VideoDecoder";
    const cfg = cfgOf;
    try { if (!(await VideoDecoder.isConfigSupported(cfg)).supported) return "H.264 config not supported"; }
    catch (e) { return `H.264 config not supported (${e.name})`; }
    let frames = 0, err = null;
    try {
      const d = new VideoDecoder({ output: (f) => { frames++; f.close(); }, error: (e) => { err = e; } });
      d.configure(cfg);
      d.decode(new EncodedVideoChunk({ timestamp: 0, type: "key", data: Uint8Array.from(atob(key), (c) => c.charCodeAt(0)) }));
      await d.flush();
    } catch (e) { err = err || e; }
    if (err) return `H.264 supported, but noVNC's probe frame failed to decode (${err.name}: ${err.message})`;
    return frames ? null : "H.264 supported, but noVNC's probe frame gave no picture";
  }, [key, cfgOf]);
  if (why) {
    // REQUIRE_H264=1 (CI) makes it a failure, not a skip.
    console.log(`${process.env.REQUIRE_H264 === "1" ? "FAIL" : "SKIP"} (${engine}, no trace checks run): ${why}`);
    process.exit(process.env.REQUIRE_H264 === "1" ? 1 : 0);
  }
  const off = await run(false);
  assert(!off.patched && off.frames === 4 && off.posted.length === 0, `trace off changed something: ${JSON.stringify(off)}`);
  const on = await run(true);
  assert(on.patched && on.frames === 5, `decoder: ${JSON.stringify(on)}`);
  // Four decoded frames (two sharing a timestamp), three of them drawn and copied once; the
  // empty flip and the plain draw added none.
  assert(on.early.decode === 4 && on.early.draw === 3 && on.early.nextRaf === 3, `counts ${JSON.stringify(on.early)}`);
  const report = on.posted.find((m) => m.ev === "trace");
  assert(report && /decode n=\d+ p50=[\d.]+/.test(report.text) && /draw n=\d+/.test(report.text) && /nextRaf n=\d+/.test(report.text), `report: ${JSON.stringify(on.posted)}`);
  console.log(`PASS (${engine}, ${checks} checks): trace off leaves VideoDecoder alone; on: ${report.text}`);
} finally {
  await browser.close();
}
