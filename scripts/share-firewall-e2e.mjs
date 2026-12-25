// The Share page says so while Windows Firewall blocks the app, and stops once it doesn't.
// Real home page with a fixture IPC host. Run with node scripts/share-firewall-e2e.mjs.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const playwright = await import(process.env.PLAYWRIGHT ? pathToFileURL(process.env.PLAYWRIGHT).href : 'playwright');
const root = fileURLToPath(new URL('../web/', import.meta.url));
const server = http.createServer((req, res) => {
  const p = new URL(req.url, 'http://localhost').pathname;
  try {
    const data = fs.readFileSync(path.join(root, p === '/' ? 'index.html' : p));
    res.setHeader('Content-Type', p.endsWith('.js') ? 'text/javascript' : p.endsWith('.css') ? 'text/css' : 'text/html');
    res.end(data);
  } catch {
    res.writeHead(404).end();
  }
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const browser = await playwright.chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
try {
  for (const [lang, agent, network] of [['ko', 'Windows NT 10.0; Win64; x64', '‘공용’'], ['en', 'Windows NT 10.0; Win64; x64', '‘Public’'], ['ko', 'Macintosh; Intel Mac OS X 14_0', null]]) {
    const page = await browser.newPage({ userAgent: `Mozilla/5.0 (${agent}) AppleWebKit/537.36` });
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    await page.clock.install();
    await page.addInitScript(() => {
      window.sent = [];
      window.blocked = null;
      window.ipc = { postMessage: raw => {
        const m = JSON.parse(raw);
        sent.push(m);
        if (m.cmd === 'firewall') queueMicrotask(() => itda.recv({ type: 'firewall', blocked }));
      } };
    });
    await page.goto(`http://127.0.0.1:${server.address().port}/?lang=${lang}`);
    const asked = () => page.evaluate(() => sent.filter(m => m.cmd === 'firewall').length);
    await page.evaluate(() => itda.recv({ type: 'state', hosts: [], found: [], settings: { onboarded: true, theme: 'light', defaults: {}, web: { on: false, port: 8780 }, share: { on: false, port: 5900 } } }));
    await page.locator('.nav-item[data-page="share"]').click();
    await page.clock.runFor(5000);
    assert.equal(await asked(), 0, 'asked while nothing is shared');

    await page.evaluate(() => { S.settings.web.on = true; itda.recv({ type: 'web', running: true, port: 8780, urls: [], pin: '000000', sessions: [] }); });
    await page.clock.runFor(2500);
    if (!network) {
      assert.equal(await asked(), 0, 'asked about Windows Firewall on a Mac');
      continue;
    }
    const notice = page.locator('#firewall-blocked');
    assert.equal(await notice.count(), 0);
    // Windows asks a moment after sharing starts, and blocks until it is answered.
    await page.locator('#web-port').focus();
    await page.evaluate(() => { blocked = 'Public'; });
    await page.clock.runFor(2500);
    assert((await notice.innerText()).includes(network), await notice.innerText());
    await notice.getByRole('button').click();
    assert.equal(await page.evaluate(() => sent.findLast(m => m.cmd !== 'firewall').cmd), 'firewall_settings');
    // The same answer again leaves the page alone: someone may be typing there.
    await page.locator('#web-port').fill('87');
    await page.clock.runFor(6500);
    assert.equal(await page.locator('#web-port').inputValue(), '87');
    await page.evaluate(() => { blocked = null; });
    await page.clock.runFor(2500);
    assert.equal(await notice.count(), 0, 'the notice stayed after it was allowed');
    await page.locator('.nav-item[data-page="all"]').click();
    const before = await asked();
    await page.clock.runFor(6500);
    assert.equal(await asked(), before, 'asked away from the Share page');
    assert.deepEqual(errors, []);
    console.log(`PASS: ${lang} notice while Windows Firewall blocks the app`);
  }
} finally {
  await browser.close();
  server.close();
}
