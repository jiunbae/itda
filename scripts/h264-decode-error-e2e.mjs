// A decoder error on H.264 from a computer without high-performance mode (Windows "Share this PC", any
// non-HP host): the real viewer (viewer.js) and the bundled noVNC (novnc.min.js), with a deterministic
// VideoDecoder fixture that outputs real VideoFrames (one solid colour each) and fails where told. On
// the same connection, after an asynchronous EncodingError (the decoder closes, its queued frames never
// come out), the viewer must keep asking for updates, draw nothing for the lost frames, wait for a key
// frame, ask the server for one (a full request, at most one a second), and show the next key frame and
// what follows on a new decoder; after a few such failures it lists no H.264 any more. No reconnect. That handled
// EncodingError is logged once with its cause (console.error) and is no page error; a decoder error
// of another kind and a replaced decoder's late error are still thrown (page errors), a late output
// leaves the new decoder alone, a decode() that throws at once does not hold the queue either, and
// an unrelated script error still reaches the page. A context reset (flags 1) in the same update:
// the reset context's failing decoder drops only its own frame. HP=1: the same failure from a high-performance
// host still goes to viewer.js's hpUndecodable first (it reconnects through Screen Sharing), and the
// error is logged once, no page error.
//   [HP=1] [PLAYWRIGHT=/path/to/playwright/index.mjs] [ENGINE=webkit] [NOVNC=/path/to/novnc.min.js] node scripts/h264-decode-error-e2e.mjs
// NOVNC serves another bundle in place of web/viewer/novnc.min.js (to show the old one fails here).
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { fileURLToPath, pathToFileURL } from 'node:url';
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const pw = await import(process.env.PLAYWRIGHT ? pathToFileURL(process.env.PLAYWRIGHT).href : 'playwright');
const engine = process.env.ENGINE === 'webkit' ? 'webkit' : 'chromium';
const bundle = process.env.NOVNC ? path.resolve(process.env.NOVNC) : path.join(root, 'web/viewer/novnc.min.js');
const W = 64, H = 48;
const HP = process.env.HP === '1';
const host = HP ? { id: 'mac', label: 'Mac', name: 'Mac', host: 'mac.local', kind: 'vnc', os: 'mac', hp: { on: true }, opts: {} }
  : { id: 'pc', label: 'PC', name: 'PC', host: 'pc.local', kind: 'vnc', os: 'windows', hp: { on: false }, opts: {} };

// H.264 payloads the bundled parser splits as a real stream: SPS (profile 0x64), PPS, then slices whose
// body carries the fixture's instructions: C0 <i> = output colour i, DEADBEEF = fail asynchronously
// (EncodingError), FEED = fail asynchronously (OperationError), BAD0 = throw from decode() at once.
const nal = (...b) => [0, 0, 0, 1, ...b];
const SPS = nal(0x67, 0x64, 0x00, 0x1f, 0xac), PPS = nal(0x68, 0xef, 0x3c);
const idr = i => Buffer.from([...SPS, ...PPS, ...nal(0x65, 0x88, 0xc0, i, 0x80)]);
const p = i => Buffer.from(nal(0x41, 0x9a, 0xc0, i, 0x80));
const pFail = () => Buffer.from(nal(0x41, 0x9a, 0xde, 0xad, 0xbe, 0xef, 0x80));
const pOp = () => Buffer.from(nal(0x41, 0x9a, 0xfe, 0xed, 0x80));
const pThrow = () => Buffer.from(nal(0x41, 0x9a, 0xba, 0xd0, 0x80));
const COLOURS = [[220, 30, 30], [30, 200, 30], [30, 30, 220], [220, 220, 30], [30, 200, 200], [200, 30, 200], [240, 140, 20], [120, 120, 120], [250, 250, 250]];

const server = http.createServer((req, res) => {
  const url = new URL(req.url, 'http://localhost');
  const json = v => { res.setHeader('Content-Type', 'application/json'); res.end(JSON.stringify(v)); };
  if (url.pathname === '/api/hosts') return json([host]);
  if (url.pathname === '/api/accounts') return json([]);
  if (url.pathname.startsWith('/api/')) return json({ local: true, ok: true });
  const name = url.pathname === '/' ? 'index.html' : url.pathname.slice(1);
  if (name === 'novnc.min.js') { res.setHeader('Content-Type', 'text/javascript'); return res.end(fs.readFileSync(bundle)); }
  const file = path.resolve(root, /^(i18n\.js|locales\/[\w.-]+\.js)$/.test(name) ? 'web' : 'web/viewer', name);
  if (!file.startsWith(path.join(root, 'web') + path.sep) || !fs.existsSync(file) || !fs.statSync(file).isFile()) { res.writeHead(404); return res.end(); }
  res.setHeader('Content-Type', name.endsWith('.js') ? 'text/javascript' : name.endsWith('.css') ? 'text/css' : 'text/html'); res.end(fs.readFileSync(file));
});
// The RFB server: RFB 3.8, no auth, a W×H framebuffer; each update goes out only for a request.
const frame = (d, op = 2) => { const n = d.length; const h = n < 126 ? Buffer.from([0x80 | op, n]) : Buffer.from([0x80 | op, 126, n >> 8, n & 255]); return Buffer.concat([h, d]); };
const sessions = [];
server.on('upgrade', (req, socket) => {
  const accept = createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ' + accept + '\r\nSec-WebSocket-Protocol: binary\r\n\r\n');
  const s = { url: req.url, requests: 0, full: 0, encs: [], waiters: [], send: d => socket.write(frame(d)) };
  s.request = (n, ms = 5000) => new Promise(ok => { if (s.requests >= n) return ok(true); const t = setTimeout(() => ok(false), ms); s.waiters.push(() => s.requests >= n && (clearTimeout(t), ok(true), true)); });
  sessions.push(s);
  socket.on('error', () => {});
  s.send(Buffer.from('RFB 003.008\n'));
  let wire = Buffer.alloc(0), input = Buffer.alloc(0), phase = 0;
  const consume = () => { for (;;) {
    if (phase === 0) { if (input.length < 12) return; input = input.subarray(12); phase = 1; s.send(Buffer.from([1, 1])); }
    else if (phase === 1) { if (input.length < 1) return; input = input.subarray(1); phase = 2; s.send(Buffer.alloc(4)); }
    else if (phase === 2) { if (input.length < 1) return; input = input.subarray(1); phase = 3; const init = Buffer.alloc(24); init.writeUInt16BE(W, 0); init.writeUInt16BE(H, 2); Buffer.from([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0]).copy(init, 4); s.send(init); }
    else {
      if (!input.length) return; const t = input[0]; let n = { 0: 20, 3: 10, 4: 8, 5: 6, 150: 10, 248: 9 }[t];
      if (t === 2) { if (input.length < 4) return; n = 4 + input.readUInt16BE(2) * 4; }
      if (t === 6) { if (input.length < 8) return; n = 8 + Math.abs(input.readInt32BE(4)); }
      if (t === 248) { if (input.length < 9) return; n = 9 + input[8]; }
      if (t === 251) { if (input.length < 8) return; n = 8 + input[6] * 16; }
      if (!n) { input = Buffer.alloc(0); return; }
      if (input.length < n) return;
      const m = input.subarray(0, n); input = input.subarray(n);
      if (t === 2) s.encs = Array.from({ length: (n - 4) / 4 }, (_, i) => m.readInt32BE(4 + i * 4));
      if (t === 3 && !m[1] && m.readUInt16BE(6) === W && m.readUInt16BE(8) === H) s.full++;
      if (t === 3) { s.requests++; s.waiters = s.waiters.filter(w => !w()); }
    }
  } };
  socket.on('data', c => { wire = Buffer.concat([wire, c]);
    while (wire.length >= 6) { let n = wire[1] & 127, at = 2; if (n === 126) { n = wire.readUInt16BE(2); at = 4; }
      if (wire.length < at + 4 + n) return; const m = wire.subarray(at, at + 4), d = Buffer.from(wire.subarray(at + 4, at + 4 + n)); for (let i = 0; i < n; i++) d[i] ^= m[i & 3];
      const op = wire[0] & 15; wire = wire.subarray(at + 4 + n); if (op === 8) { socket.end(); return; } input = Buffer.concat([input, d]); consume(); } });
});
// One FramebufferUpdate, one W×H H.264 rect (encoding 50) with these payloads joined; flags 1 resets.
const update = (payload, flags = 0) => { const h = Buffer.alloc(24); h.writeUInt16BE(1, 2); h.writeUInt16BE(W, 8); h.writeUInt16BE(H, 10); h.writeInt32BE(50, 12); h.writeUInt32BE(payload.length, 16); h.writeUInt32BE(flags, 20); return Buffer.concat([h, payload]); };
// One FramebufferUpdate with several W×H H.264 rects at the same place: [[payload, flags], ...].
const updates = (...rects) => { const h = Buffer.alloc(4); h.writeUInt16BE(rects.length, 2); return Buffer.concat([h, ...rects.map(([payload, flags]) => { const r = Buffer.alloc(20); r.writeUInt16BE(W, 4); r.writeUInt16BE(H, 6); r.writeInt32BE(50, 8); r.writeUInt32BE(payload.length, 12); r.writeUInt32BE(flags, 16); return Buffer.concat([r, payload]); })]); };

await new Promise(r => server.listen(0, '127.0.0.1', r));
const browser = await pw[engine].launch({ headless: true });
const fails = [], check = (ok, what) => { if (!ok) fails.push(what); console.log(`${ok ? 'ok  ' : 'FAIL'} ${what}`); };
run: try {
  const page = await browser.newPage({ viewport: { width: 800, height: 600 } }), errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.addInitScript(({ W, H, COLOURS }) => {
    window.ipcEvents = []; window.ipc = { postMessage: m => { try { ipcEvents.push(JSON.parse(m).ev); } catch (_) {} } };
    window.cerrs = []; const ce = console.error; console.error = (...a) => { cerrs.push(a.map(String).join(' ')); return ce.apply(console, a); };
    window.warns = []; const cw = console.warn; console.warn = (...a) => { warns.push(a.map(String).join(' ')); return cw.apply(console, a); };
    const has = (d, seq) => { for (let i = 0; i + seq.length <= d.length; i++) if (seq.every((b, j) => d[i + j] === b)) return i; return -1; };
    const picture = (i, timestamp) => { const c = new OffscreenCanvas(W, H), g = c.getContext('2d'); g.fillStyle = `rgb(${COLOURS[i]})`; g.fillRect(0, 0, W, H); return new VideoFrame(c, { timestamp }); };
    window.decoders = [];
    // WebCodecs' order: decode() queues; outputs come later in order; an error closes the decoder
    // first (its queue is dropped), then calls error().
    window.VideoDecoder = class {
      static async isConfigSupported(config) { return { supported: true, config }; }
      constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; this.queue = []; this.configured = 0; decoders.push(this); }
      configure(c) { if (this.state === 'closed') throw new DOMException('closed', 'InvalidStateError'); this.state = 'configured'; this.config = c; this.configured++; }
      decode(chunk) {
        if (this.state !== 'configured') throw new DOMException('not configured', 'InvalidStateError');
        const d = new Uint8Array(chunk.byteLength); chunk.copyTo(d);
        if (has(d, [0xba, 0xd0]) >= 0) throw new DOMException('bad chunk', 'DataError');
        const c = has(d, [0xc0]);
        this.queue.push({ timestamp: chunk.timestamp, fail: has(d, [0xde, 0xad, 0xbe, 0xef]) >= 0 ? 'EncodingError' : has(d, [0xfe, 0xed]) >= 0 ? 'OperationError' : null, colour: c >= 0 ? d[c + 1] : 0 }); this.decodeQueueSize++;
        setTimeout(() => this.step(), 20);
      }
      step() {
        if (this.state === 'closed') return; if (window.hold) { setTimeout(() => this.step(), 20); return; } const j = this.queue.shift(); if (!j) return; this.decodeQueueSize--;
        if (j.fail) { this.state = 'closed'; this.queue = []; this.decodeQueueSize = 0; this.init.error(new DOMException(j.fail === 'EncodingError' ? 'Decoder failure' : 'Operation failed', j.fail)); return; }
        this.init.output(picture(j.colour, j.timestamp - (window.skew || 0)));
      }
      flush() { return new Promise(ok => { const t = () => (this.queue.length ? setTimeout(t, 5) : ok()); t(); }); }
      close() { this.state = 'closed'; this.queue = []; }
      // Not WebCodecs: a replaced decoder's output or error arriving late, to show it is ignored.
      failNow() { this.state = 'closed'; this.queue = []; this.decodeQueueSize = 0; this.init.error(new DOMException('Decoder failure', 'EncodingError')); }
      late(kind) { if (kind === 'output') this.init.output(picture(8, 1)); else setTimeout(() => this.init.error(new DOMException('late', 'EncodingError'))); }
    };
  }, { W, H, COLOURS });
  await page.goto(`http://127.0.0.1:${server.address().port}/?open=${host.id}`);
  const wait = async (fn, arg, ms = 5000) => { const t = Date.now(); for (;;) { const v = await page.evaluate(fn, arg); if (v) return v; if (Date.now() - t > ms) return null; await new Promise(r => setTimeout(r, 20)); } };
  const colour = () => page.evaluate(([w, h]) => { const c = document.querySelector('#screen canvas'); if (!c || c.width !== w) return null; return [...c.getContext('2d').getImageData(w >> 1, h >> 1, 1, 1).data.slice(0, 3)]; }, [W, H]);
  const near = (a, i) => !!a && a.every((v, k) => Math.abs(v - COLOURS[i][k]) <= 6);
  const shows = async (i, ms = 5000) => { const t = Date.now(); for (;;) { const c = await colour(); if (near(c, i)) return true; if (Date.now() - t > ms) return false; await new Promise(r => setTimeout(r, 20)); } };
  const h264 = () => page.evaluate(w => decoders.filter(d => d.config && d.config.codedWidth === w).map(d => ({ state: d.state, configured: d.configured })), W);
  const s = await (async () => { const t = Date.now(); while (!sessions.length && Date.now() - t < 10000) await new Promise(r => setTimeout(r, 20)); return sessions[0]; })();
  check(!!s && await s.request(1, 10000), 'the viewer connects and asks for the first update');
  let n = s.requests;
  const send = async (payload, flags, what) => { const asked = await s.request(n, 5000); check(asked, `${what}: the viewer asked for it`); if (!asked) return false; n++; s.send(update(payload, flags)); return true; };

  // A normal start: key frame, then a P frame.
  await send(idr(0), 1, 'key frame (colour 0)'); check(await shows(0), 'key frame drawn');
  // WebKit's frames can come out a microsecond off: still that frame.
  await page.evaluate(() => { window.skew = 1; });
  await send(p(7), 0, 'P frame a microsecond off (colour 7)'); check(await shows(7), 'a frame whose time comes back a microsecond off is drawn');
  await page.evaluate(() => { window.skew = 0; });
  await send(p(1), 0, 'P frame (colour 1)'); check(await shows(1), 'P frame drawn');
  // One update with two frames: the first fails asynchronously, so the second never comes out either.
  const errs0 = errors.length;
  await send(Buffer.concat([pFail(), p(2)]), 0, 'failing frame + one more in the same update');
  check(!!await wait(n0 => window.decoders.some(d => d.state === 'closed' && d.config?.codedWidth === 64), null), 'the decoder closed on the error');
  if (HP) {
    check(!!await wait(() => warns.some(w => w.startsWith('high-performance video could not be decoded: Decoder failure'))), 'HP: hpUndecodable saw the error');
    const t = Date.now(); while (sessions.length < 2 && Date.now() - t < 8000) await new Promise(r => setTimeout(r, 20));
    check(sessions.length === 2, `HP: the window reconnects once (${sessions.length} connections)`);
    await new Promise(r => setTimeout(r, 300));
    check(errors.length === errs0, `HP: no page error (${errors.slice(errs0).join(' | ')})`);
    const hpLogged = await page.evaluate(() => cerrs.filter(e => e.includes('Failed to decode frame:')));
    check(hpLogged.length === 1 && hpLogged[0].includes('(EncodingError; 2 frame(s) dropped'), `HP: its cause is logged once (${hpLogged.join(' | ')})`);
    break run;
  }
  check(await s.request(n, 5000), 'the viewer still asks for the next update after the decoder error');
  await new Promise(r => setTimeout(r, 200));
  check(errors.length === errs0, `the handled EncodingError is no page error (${errors.slice(errs0).join(' | ')})`);
  const logged = await page.evaluate(() => cerrs.filter(e => e.includes('Failed to decode frame:')));
  check(logged.length === 1 && /^Failed to decode frame: Decoder failure \(EncodingError; 2 frame\(s\) dropped, waiting for a key frame\)$/.test(logged[0]), `its cause is logged once (${logged.join(' | ')})`);
  check(near(await colour(), 1), 'nothing drawn for the two lost frames (still colour 1)');
  // Until a key frame: skipped with the usual warning.
  const w0 = (await page.evaluate(() => warns.length));
  const full0 = s.full;
  await send(p(3), 0, 'P frame after the error (colour 3)');
  check(!!await wait(k => warns.slice(k).some(w => w.includes('Missing key frame')), w0), 'a P frame waits for a key frame');
  check(near(await colour(), 1), 'the P frame is not drawn');
  // Asked for once: servers send a key frame only on request, and frames keep coming meanwhile.
  const until = async (fn, ms = 3000) => { const t = Date.now(); while (!fn() && Date.now() - t < ms) await new Promise(r => setTimeout(r, 20)); return fn(); };
  check(await until(() => s.full > full0), 'the viewer asks the server for a key frame (a full request)');
  await send(p(3), 0, 'another P frame before the key frame'); await new Promise(r => setTimeout(r, 200));
  check(s.full === full0 + 1, `and doesn't ask again at once (${s.full - full0} full requests)`);
  // The next key frame on the same connection: a new decoder, drawn; then its P frames.
  await send(idr(4), 0, 'key frame on the same connection (colour 4)'); check(await shows(4), 'drawing resumes with the key frame');
  await send(p(5), 0, 'P frame (colour 5)'); check(await shows(5), 'and the frames after it');
  const decs = await h264();
  check(decs.length === 2 && decs[0].state === 'closed' && decs[1].state === 'configured' && decs.every(d => d.configured === 1), `a second decoder, configured once (${JSON.stringify(decs)})`);
  // The failed decoder's late output and late error, while the new decoder holds a frame (colour 6):
  // the late output is dropped, the late error is still thrown, and the held frame is drawn.
  const errs1 = errors.length;
  await page.evaluate(() => { window.hold = true; });
  await send(p(6), 0, 'P frame held in the new decoder (colour 6)');
  check(!!await wait(w => decoders.filter(d => d.config?.codedWidth === w)[1]?.queue.length === 1, W), 'the new decoder holds the frame');
  await page.evaluate(w => { const old = decoders.find(d => d.config?.codedWidth === w); old.late('output'); old.late('error'); }, W);
  await new Promise(r => setTimeout(r, 100));
  check(near(await colour(), 5), 'the late output is not drawn');
  await page.evaluate(() => { window.hold = false; });
  check(await shows(6), 'the held frame is drawn after the late callbacks');
  await new Promise(r => setTimeout(r, 200));
  check(!errors.slice(errs1).some(e => /Pending frame queue empty|timestamp mismatch/.test(e)), `the late output is dropped (${errors.slice(errs1).join(' | ')})`);
  check(errors.slice(errs1).filter(e => /Failed to decode frame: late/.test(e)).length === 1, 'the late error is still thrown once');
  await send(p(2), 0, 'P frame after the late callbacks (colour 2)'); check(await shows(2), 'the new decoder still draws');
  // decode() throwing at once (decoder stays configured): that frame is skipped, the queue goes on.
  await send(pThrow(), 0, 'a frame decode() refuses at once');
  check(await s.request(n, 5000), 'the viewer asks for the next update after the refused frame');
  check(!!await wait(() => warns.some(w => w.startsWith('Failed to decode:'))), 'the refusal is logged as before');
  await send(p(7), 0, 'P frame after the refused one (colour 7)'); check(await shows(7), 'drawing goes on');
  // Another kind of decoder error on the current decoder: its frames go too, but it is still thrown.
  const errs2 = errors.length, logs2 = await page.evaluate(() => cerrs.length);
  await send(Buffer.concat([pOp(), p(1)]), 0, 'a frame failing with OperationError + one more');
  check(await s.request(n, 5000), 'the viewer asks for the next update after the OperationError');
  await new Promise(r => setTimeout(r, 200));
  check(errors.slice(errs2).length === 1 && /Failed to decode frame: Operation failed/.test(errors.at(-1) || ''), `the OperationError is still thrown once (${errors.slice(errs2).join(' | ')})`);
  check(!(await page.evaluate(k => cerrs.slice(k), logs2)).some(e => e.includes('Failed to decode frame:')), 'and not logged as handled');
  check(near(await colour(), 7), 'nothing drawn for its frames (still colour 7)');
  await send(idr(3), 0, 'key frame after the OperationError (colour 3)'); check(await shows(3), 'drawing resumes with the key frame');
  // One update, two rects at the same place: a frame for the current context, then a key frame
  // with flags 1 (a new context, a new decoder). The old context's decoder fails while both are
  // held: its frame is dropped (logged once, no page error), and the new context's frame is drawn.
  {
    const errs4 = errors.length, logs4 = await page.evaluate(() => cerrs.length);
    const before = await page.evaluate(w => decoders.filter(d => d.config?.codedWidth === w).length, W);
    await page.evaluate(() => { window.hold = true; });
    const asked = await s.request(n, 5000); check(asked, 'reset update: the viewer asked for it');
    n++; s.send(updates([p(4), 0], [idr(5), 1]));
    check(!!await wait(([w, k]) => { const l = decoders.filter(d => d.config?.codedWidth === w); return l.length === k + 1 && l[k - 1].queue.length === 1 && l[k].queue.length === 1; }, [W, before]), 'reset update: the old and the new context each hold a frame');
    // The failure runs in a timer (a page error if it throws), and hold is let go only after it.
    await page.evaluate(([w, k]) => new Promise(done => { const old = decoders.filter(d => d.config?.codedWidth === w)[k - 1]; setTimeout(() => { try { old.failNow(); } finally { done(); } }); }), [W, before]);
    await page.evaluate(() => { window.hold = false; });
    check(await shows(5), 'reset update: the new context\'s key frame is drawn');
    check(errors.length === errs4, `reset update: the reset context's EncodingError is no page error (${errors.slice(errs4).join(' | ')})`);
    const l4 = (await page.evaluate(k => cerrs.slice(k), logs4)).filter(e => e.includes('Failed to decode frame:'));
    check(l4.length === 1 && l4[0].includes('(EncodingError; 1 frame(s) dropped'), `reset update: its cause is logged once (${l4.join(' | ')})`);
    await send(p(6), 0, 'P frame on the new context (colour 6)'); check(await shows(6), 'reset update: the new context goes on');
  }
  // A decoder that fails again and again: after a few key frames the viewer goes on without H.264.
  {
    check(s.encs.includes(50), 'H.264 is still listed after the failures so far');
    let rounds = 0;
    for (; rounds < 5 && s.encs.includes(50); rounds++) {
      await new Promise(r => setTimeout(r, 1050));
      const f = s.full, closed = await page.evaluate(() => decoders.filter(d => d.state === 'closed').length);
      await send(idr(1), 0, `round ${rounds + 1}: key frame`); await send(pFail(), 0, `round ${rounds + 1}: a failing frame`);
      check(!!await wait(k => decoders.filter(d => d.state === 'closed').length > k, closed), `round ${rounds + 1}: the decoder closed`);
      await send(p(2), 0, `round ${rounds + 1}: a frame without its key frame`);
      check(await until(() => s.full > f), `round ${rounds + 1}: a full request`);
    }
    check(!s.encs.includes(50) && s.encs.includes(16) && rounds >= 2, `H.264 leaves the list, ZRLE stays (after ${rounds} more failures)`);
  }
  // An unrelated script error still reaches the page.
  const errs3 = errors.length;
  await page.evaluate(() => { setTimeout(() => { throw new Error('unrelated app exception'); }); });
  await new Promise(r => setTimeout(r, 200));
  check(errors.slice(errs3).length === 1 && errors.at(-1).includes('unrelated app exception'), 'an unrelated script error is still a page error');
  check(sessions.length === 1, `one connection throughout (${sessions.length})`);
  check(!(await page.evaluate(() => ipcEvents)).some(e => e === 'reconnecting' || e === 'error'), 'no drop, reconnect or error reported to the app');
} catch (e) { fails.push('exception: ' + (e && e.message || e)); console.log('FAIL exception', e && e.message || e); }
finally { await browser.close(); server.close(); }
console.log(`h264-decode-error e2e (${engine}${HP ? ', HP' : ''}, ${path.basename(bundle)} ${createHash('sha256').update(fs.readFileSync(bundle)).digest('hex').slice(0, 16)}): ${fails.length ? 'FAIL ' + fails.length : 'ok'}`);
process.exit(fails.length ? 1 : 0);
