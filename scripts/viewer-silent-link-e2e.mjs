// A browser's link that ends without a word (a network gone for a while, a computer that slept):
// nothing closes the socket, so the page has to find out. The real viewer page and the real
// noVNC against synthetic gateways on 127.0.0.1, one for each case, at the same time:
//  - still: the screen just doesn't change for 26 s; the viewer stays, and nothing reconnects;
//  - closed: the gateway has given the connection up, the page wasn't told: it reconnects;
//  - gone: nothing answers any more: the page says so, and reopens the screen once it does.
// And the app's own window (?open=), whose gateway is the app itself:
//  - appClosed: the relay has ended and the window wasn't told (WebKit, on a Mac that ran out of
//    memory): it reconnects by itself;
//  - appStill: a screen that doesn't change stays, and nothing reconnects;
//  - appBusy: no answer for a while: the window stays, nothing reconnects, and the app is told which
//    connection it is (it replaces WebKit's network process if that one is over: home_mac.rs).
// No real host, account or network. ENGINE=webkit runs it in WebKit.
//   PLAYWRIGHT=/path/to/playwright/index.mjs [ENGINE=webkit] node scripts/viewer-silent-link-e2e.mjs
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {fileURLToPath, pathToFileURL} from 'node:url';
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const pw = await import(process.env.PLAYWRIGHT ? pathToFileURL(process.env.PLAYWRIGHT).href : 'playwright');
const engine = process.env.ENGINE === 'webkit' ? 'webkit' : 'chromium';
const executablePath = engine === 'webkit' ? process.env.WEBKIT : process.env.CHROMIUM;
const u16 = (n) => { const b = Buffer.alloc(2); b.writeUInt16BE(n); return b; };
const u32 = (n) => { const b = Buffer.alloc(4); b.writeUInt32BE(n >>> 0); return b; };
const W = 64, H = 48;

async function gateway() {
  const g = { links: 0, mute: false, held: [], open: new Set(), asked: 0, sockets: new Set() };
  const server = http.createServer((req, res) => {
    if (g.mute) return g.held.push(res);
    const url = new URL(req.url, 'http://x');
    const json = (v) => { res.setHeader('Content-Type', 'application/json'); res.end(JSON.stringify(v)); };
    if (url.pathname === '/api/me') {
      const attempt = url.searchParams.get('attempt');
      if (attempt) g.asked++;
      return json({ ok: true, local: false, viewing: attempt ? g.open.has(attempt) : null });
    }
    if (url.pathname === '/api/hosts') return json([{ id: 'pc', label: 'Studio', host: '192.0.2.4', os: 'windows', kind: 'vnc', has_pw: true, account: '' }]);
    if (url.pathname === '/api/accounts') return json([]);
    if (url.pathname.startsWith('/api/')) return json({ ok: true });
    const name = url.pathname === '/' ? 'viewer/index.html' : /^\/(i18n\.js|locales\/[\w.-]+\.js)$/.test(url.pathname) ? url.pathname.slice(1) : `viewer/${path.basename(url.pathname)}`;
    const file = path.join(root, 'web', name);
    if (!fs.existsSync(file)) { res.writeHead(404); return res.end(); }
    res.setHeader('Content-Type', name.endsWith('.js') ? 'text/javascript' : name.endsWith('.css') ? 'text/css' : 'text/html');
    res.end(fs.readFileSync(file));
  });
  server.on('connection', (s) => { g.sockets.add(s); s.on('close', () => g.sockets.delete(s)); });
  server.on('upgrade', (req, socket) => {
    if (g.mute) return;
    g.links++;
    g.open.add(new URL(req.url, 'http://x').searchParams.get('attempt'));
    const accept = createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\nSec-WebSocket-Protocol: binary\r\n\r\n`);
    const send = (d) => socket.write(Buffer.concat([d.length < 126 ? Buffer.from([0x82, d.length]) : Buffer.concat([Buffer.from([0x82, 126]), u16(d.length)]), d]));
    let wire = Buffer.alloc(0), input = Buffer.alloc(0), phase = 0, drawn = false;
    const read = () => {
      const need = [12, 1, 1][phase] ?? 0;
      if (phase < 3) {
        if (input.length < need) return;
        input = input.subarray(need); phase++;
        if (phase === 1) send(Buffer.from([1, 1]));
        if (phase === 2) send(u32(0));
        if (phase === 3) { const n = Buffer.from('fixture'); send(Buffer.concat([u16(W), u16(H), Buffer.from([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]), u32(n.length), n])); }
        return read();
      }
      // One picture, then a screen that doesn't change.
      if (!drawn && input.length) { drawn = true; send(Buffer.concat([Buffer.from([0, 0]), u16(1), u16(0), u16(0), u16(W), u16(H), u32(0), Buffer.alloc(W * H * 4, 0x80)])); }
      input = Buffer.alloc(0);
    };
    send(Buffer.from('RFB 003.008\n'));
    socket.on('error', () => {});
    socket.on('data', (d) => {
      wire = Buffer.concat([wire, d]);
      while (wire.length >= 6) {
        let n = wire[1] & 127, at = 2;
        if (n === 126) { n = wire.readUInt16BE(2); at = 4; }
        if (wire.length < at + 4 + n) return;
        const key = wire.subarray(at, at + 4), pl = Buffer.from(wire.subarray(at + 4, at + 4 + n));
        for (let i = 0; i < n; i++) pl[i] ^= key[i & 3];
        // (A close isn't answered: nothing on this link is, once it is dead.)
        const op = wire[0] & 15; wire = wire.subarray(at + 4 + n);
        if (op === 1 || op === 2 || op === 0) { input = Buffer.concat([input, pl]); read(); }
      }
    });
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  g.url = `http://127.0.0.1:${server.address().port}/?lang=en`;
  g.close = () => { for (const s of g.sockets) s.destroy(); server.close(); };
  return g;
}

const pause = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(what, ok, ms) {
  const end = Date.now() + ms;
  while (!(await ok())) { if (Date.now() > end) throw new Error(`${what}: not within ${ms / 1000} s`); await pause(100); }
}
const browser = await pw[engine].launch(executablePath ? { executablePath } : {});
const gateways = [], errors = [];
async function watching(app = false) {
  const g = await gateway(); gateways.push(g);
  // (A context each: a hidden tab doesn't ask.)
  const page = await (await browser.newContext({ locale: 'en-US', viewport: { width: 420, height: 800 }, serviceWorkers: 'block' })).newPage();
  page.on('pageerror', (e) => errors.push(e.message));
  if (app) await page.addInitScript(() => { window.sent = []; window.ipc = { postMessage: (m) => { try { const v = JSON.parse(m); window.sent.push(v.ev); if (v.ev === 'link-stuck') window.stuck = v.attempt; } catch { /* not an event */ } } }; });
  await page.goto(app ? `${g.url}&open=pc` : g.url);
  if (!app) await page.locator('.host .open').first().click();
  await page.waitForFunction(() => document.querySelector('#screen canvas')?.width === 64 && document.querySelector('#status').hidden, null, { timeout: 15000 });
  assert.equal(g.links, 1);
  return { g, page, card: async () => (await page.locator('#status').isVisible()) ? page.locator('#status').innerText() : '' };
}
const cases = {
  async still() {
    const { g, card } = await watching();
    await pause(26000);
    assert.equal(g.links, 1, 'a still screen was reconnected');
    assert.equal(await card(), '', 'a still screen was called lost');
    assert.ok(g.asked >= 1 && g.asked <= 3, `asked ${g.asked} times in 26 s`);
  },
  async closed() {
    const { g, card } = await watching();
    g.open.clear();
    await until('a new connection', () => g.links === 2, 22000);
    await until('the screen again', async () => (await card()) === '', 5000);
  },
  async gone() {
    const { g, card } = await watching();
    g.mute = true;
    await until('told that the computer is out of reach', async () => /Can’t reach the computer/.test(await card()), 38000);
    g.mute = false; g.open.clear();
    for (const r of g.held.splice(0)) r.destroy();
    await until('the screen reopened by itself', async () => g.links === 2 && (await card()) === '', 20000);
  },
  async appClosed() {
    const { g, page, card } = await watching(true);
    g.open.clear();
    await until('a new connection', () => g.links === 2, 22000);
    await until('the screen again', async () => (await card()) === '' && await page.evaluate(() => window.sent.includes('reconnected')), 5000);
    assert.ok(!await page.evaluate(() => window.sent.includes('error')), 'the window gave up');
  },
  async appStill() {
    const { g, card } = await watching(true);
    await pause(26000);
    assert.equal(g.links, 1, 'a still screen was reconnected');
    assert.equal(await card(), '', 'a still screen was called lost');
    assert.ok(g.asked >= 1 && g.asked <= 3, `asked ${g.asked} times in 26 s`);
  },
  async appBusy() {
    const { g, page, card } = await watching(true);
    g.mute = true;
    await until('the app told', () => page.evaluate(() => !!window.stuck), 40000);
    assert.ok(g.held.length >= 3, `told after ${g.held.length} unanswered`);
    assert.ok(g.open.has(await page.evaluate(() => window.stuck)), 'another connection was named');
    assert.equal(await card(), '', 'a busy app was called lost');
    g.mute = false;
    for (const r of g.held.splice(0)) r.destroy();
    await until('asked again and answered', () => g.asked >= 1, 10000);
    assert.equal(g.links, 1, 'a busy app was reconnected');
    assert.ok(!await page.evaluate(() => window.sent.includes('reconnecting')), 'a drop was reported');
  },
};
try {
  const names = Object.keys(cases).filter((n) => !process.env.ONLY || n === process.env.ONLY);
  const done = await Promise.allSettled(names.map((n) => cases[n]()));
  done.forEach((d, i) => console.log(`${names[i]}: ${d.status === 'fulfilled' ? 'ok' : d.reason.message}`));
  assert.deepEqual(errors, []);
  if (done.some((d) => d.status === 'rejected')) process.exitCode = 1;
  else console.log(`viewer-silent-link ${engine}: ok`);
} finally { await browser.close(); for (const g of gateways) g.close(); }
