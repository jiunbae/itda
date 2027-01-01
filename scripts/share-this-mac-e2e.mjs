// A phone lists saved devices only, so the Mac's Share page offers to add this Mac itself.
// Real home page with a fixture IPC host. Run with node scripts/share-this-mac-e2e.mjs.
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
const shots = process.env.SCREENSHOT_DIR;
if (shots) fs.mkdirSync(shots, { recursive: true });
try {
  for (const [lang, agent] of [['ko', 'Macintosh; Intel Mac OS X 14_0'], ['en', 'Macintosh; Intel Mac OS X 14_0'], ['ko', 'Windows NT 10.0; Win64; x64']]) {
    const mac = agent.startsWith('Mac');
    const page = await browser.newPage({ userAgent: `Mozilla/5.0 (${agent}) AppleWebKit/537.36`, viewport: { width: 1100, height: 760 } });
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    await page.addInitScript(() => {
      window.sent = [];
      window.ipc = { postMessage: raw => sent.push(JSON.parse(raw)) };
    });
    await page.goto(`http://127.0.0.1:${server.address().port}/?lang=${lang}`);
    const state = (hosts, on) => page.evaluate(([hosts, on]) => {
      itda.recv({ type: 'state', hosts, found: [], settings: { onboarded: true, theme: 'light', defaults: {}, web: { on, port: 8780 }, share: { on: false, port: 5900 } } });
      if (on) itda.recv({ type: 'web', running: true, port: 8780, urls: [{ url: 'http://192.0.2.7:8780/', kind: 'lan' }], pin: '000000', sessions: [] });
    }, [hosts, on]);
    const card = page.locator('#add-this-mac');
    await state([], false);
    await page.evaluate(mac => itda.recv(mac
      ? { type: 'share', running: false, builtin: true, name: 'Demo Mac', local_name: 'demo-mac.local', user: 'alex', tailscale: null }
      : { type: 'share', running: false, addrs: [], viewers: [], name: 'DEMO-PC' }), mac);
    await page.locator('.nav-item[data-page="share"]').click();
    assert.equal(await card.count(), 0, 'offered before the web viewer is on');
    await state([], true);
    if (!mac) {
      assert.equal(await card.count(), 0, 'offered on a Windows PC, which lists itself');
      console.log('PASS: Windows is left as it was');
      continue;
    }
    // Another saved device doesn't stand for this Mac; any of its own addresses does.
    const other = { id: 'o', name: 'Studio', host: 'studio.local', os: 'mac', kind: '', opts: {} };
    await state([other], true);
    assert.equal(await card.count(), 1);
    for (const host of ['127.0.0.1', 'localhost:5900', 'Demo-Mac.local', '192.0.2.7']) {
      await state([other, { ...other, id: 'me', host }], true);
      assert.equal(await card.count(), 0, `still offered with ${host} saved`);
    }
    await state([{ ...other, host: 'demo-mac.local', kind: 'files' }], true);
    assert.equal(await card.count(), 1, 'a files-only entry has no screen for the phone');

    await state([], true);
    if (shots) await page.screenshot({ path: path.join(shots, `share-this-mac-${lang}.png`) });
    await card.locator('[data-act="sys-sharing"]').click();
    assert.match(await page.evaluate(() => sent.at(-1).url), /Sharing-Settings/);
    await card.locator('[data-act="add-this-mac"]').click();
    const box = page.locator('.dialog.wide');
    assert.match(await box.innerText(), lang === 'ko' ? /^\s*이 Mac 추가/ : /^\s*Add this Mac/, 'the dialog is not named after what was pressed');
    assert.equal(await box.locator('#f-name').inputValue(), 'Demo Mac');
    assert.equal(await box.locator('#f-host').inputValue(), '127.0.0.1');
    assert.equal(await box.locator('#f-user').inputValue(), 'alex');
    assert.equal(await box.locator('[data-x="connect"]').count(), 0, 'offers to open this Mac on itself');
    assert.equal(await box.locator('#kind-hint').isVisible(), false, 'tells what to do on another device');
    assert.match(await box.locator('#self-need').innerText(), lang === 'ko' ? /화면 공유/ : /Screen Sharing/);
    await page.waitForFunction(() => document.activeElement?.id === 'f-pass');
    if (shots) await page.screenshot({ path: path.join(shots, `add-this-mac-${lang}.png`) });
    // Only the password is left to type; Enter saves without connecting.
    await page.keyboard.type('test-only');
    await page.keyboard.press('Enter');
    const saved = await page.evaluate(() => sent.findLast(m => m.cmd === 'save_host'));
    assert.deepEqual([saved.host.host, saved.host.user, saved.host.os, saved.password, saved.save_password, saved.then],
      ['127.0.0.1', 'alex', 'mac', 'test-only', true, null]);
    assert.equal(await page.evaluate(() => sent.some(m => m.cmd === 'connect')), false);
    assert.deepEqual(errors, []);
    console.log(`PASS: ${lang} this Mac can be added for the phone`);
  }
} finally {
  await browser.close();
  server.close();
}
