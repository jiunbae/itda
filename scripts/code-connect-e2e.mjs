// Connect by code: off until agreed to, then a code to show and a code to type. Real home page
// with a fixture IPC host (no servers). Run with node scripts/code-connect-e2e.mjs.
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
const CODE = 'K7M2-9QXD-4TPA';

async function check(lang, agent) {
  const page = await browser.newPage({ userAgent: `Mozilla/5.0 (${agent}) AppleWebKit/537.36`, viewport: { width: 1100, height: 760 } });
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.addInitScript(() => {
    window.sent = [];
    window.ipc = { postMessage: raw => sent.push(JSON.parse(raw)) };
  });
  await page.goto(`http://127.0.0.1:${server.address().port}/?lang=${lang}`);
  const recv = (m) => page.evaluate(m => itda.recv(m), m);
  const cmds = (cmd) => page.evaluate(cmd => sent.filter(m => m.cmd === cmd), cmd);
  const shot = async (name) => { if (shots) await page.waitForTimeout(350); if (shots) await page.screenshot({ path: path.join(shots, `code-${name}-${lang}-${agent.slice(0, 3)}.png`) }); };
  const state = (settings) => recv({ type: 'state', hosts: [], found: [], settings: { onboarded: true, theme: 'light', lang, defaults: {}, web: { on: false, port: 8780 }, share: { on: false, port: 5900 }, ...settings } });
  const box = (key) => page.locator(`#modals .scrim[data-key="${key}"]`);
  await state({});
  await page.locator('.nav-item[data-page="share"]').click();

  // Off by default: a code asks first, and "cancel" leaves everything off.
  assert.equal(await page.locator('#code-connect').isChecked(), false);
  await page.locator('[data-act="code-share"]').click();
  const consent = box('code-consent');
  assert.match(await consent.innerText(), /number 0 ?\(n0\)/);
  assert.match(await consent.innerText(), lang === 'ko' ? /인터넷 주소\(IP\)/ : /internet \(IP\) address/);
  await shot('consent');
  await consent.locator('[data-x=no]').click();
  await page.locator('.switch:has(#code-connect)').click();
  await consent.waitFor();
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('#code-connect').isChecked(), false);
  assert.equal((await cmds('settings')).length + (await cmds('code_new')).length + (await cmds('code_open')).length, 0, 'something was turned on or sent without a yes');

  // Agreed: on, and straight on to what was asked for.
  await page.locator('[data-act="code-share"]').click();
  await consent.locator('[data-x=yes]').click();
  assert.equal((await cmds('settings')).at(-1).settings.code_connect, true);
  assert.deepEqual((await cmds('code_new')).map(m => m.view_only), [false]);
  const share = box('code-share');
  const until = Math.floor(Date.now() / 1000) + 600;
  await recv({ type: 'code_shown', state: 'ready', code: CODE, until, view_only: false });
  assert.equal(await share.locator('[data-code]').innerText(), CODE);
  assert.match(await share.locator('[data-left]').innerText(), /^(10:00|9:5\d)$/);
  await shot('share');
  await share.locator('.check').click();
  assert.deepEqual((await cmds('code_new')).map(m => m.view_only), [false, true], 'view only needs a code of its own');
  await recv({ type: 'code_shown', state: 'ready', code: CODE, until, view_only: true });
  assert.equal(await share.locator('[data-x=view]').isChecked(), true);
  await recv({ type: 'code_shown', state: 'asking', who: '<img src=x onerror=alert(1)>' });
  assert.equal(await share.locator('img').count(), 0, 'a name from the other side became markup');
  await recv({ type: 'code_shown', state: 'live', who: 'Laptop', view_only: false });
  await shot('live');
  await share.locator('[data-x=close]').click();
  assert.equal((await cmds('code_cancel')).length, 0, 'closing the dialog cut a connection in use');
  assert.match(await page.locator('.share-page .banner[role=status]').innerText(), /Laptop/);
  await page.locator('[data-act="code-stop"]').click();
  assert.equal((await cmds('code_cancel')).length, 1);
  await recv({ type: 'code_shown', state: 'idle' });
  assert.equal(await page.locator('.share-page .banner[role=status]').count(), 0);
  // A code nobody looks at any more isn't left open.
  await page.locator('[data-act="code-share"]').click();
  await recv({ type: 'code_shown', state: 'ready', code: CODE, until, view_only: false });
  await share.locator('[data-x=close]').click();
  assert.equal((await cmds('code_cancel')).length, 2);
  await recv({ type: 'code_shown', state: 'idle' });

  // Typing another computer's code.
  await page.locator('[data-act="code-open"]').click();
  const open = box('code-open'), input = open.locator('#code-input');
  await input.pressSequentially('k7m29qxd4tpa');
  assert.equal(await input.inputValue(), CODE);
  await shot('open');
  await input.press('Enter');
  assert.equal((await cmds('code_open')).at(-1).code, CODE);
  await recv({ type: 'code_open', state: 'failed', error: { kind: 'code_typo', msg: '' } });
  assert.equal(await open.locator('.code-err').count(), 1);
  assert.equal(await input.inputValue(), CODE, 'a wrong character means typing it all again');
  await input.press('Enter');
  await recv({ type: 'code_open', state: 'finding' });
  assert.ok(await input.isDisabled());
  await recv({ type: 'code_open', state: 'asking' });
  await recv({ type: 'code_open', state: 'failed', error: { kind: 'code_relay', msg: 'No direct path' } });
  assert.equal(await open.locator('.tips li').count(), 2);
  await shot('relay');
  await recv({ type: 'code_open', state: 'finding' });
  await recv({ type: 'code_open', state: 'open', id: 'abc123', name: 'Studio', os: 'mac' });
  assert.equal(await open.count(), 0);
  assert.equal((await cmds('code_stop')).length, 0, 'the connection was cancelled as it opened');
  assert.match(await box('connecting').innerText(), /Studio/);
  await recv({ type: 'session', id: 'abc123', state: 'connected' });
  assert.equal(await box('connecting').count(), 0);
  // Its window failing is told here: no saved connection to retry or edit.
  await recv({ type: 'error', id: 'abc123', kind: 'lost', msg: 'It ended' });
  assert.equal(await box('error').count(), 0);
  assert.match(await open.innerText(), /It ended/);
  // Giving up while it looks stops it.
  await recv({ type: 'code_open', state: 'finding' });
  await open.locator('[data-x=close]').click();
  assert.equal((await cmds('code_stop')).length, 1);

  // Also from the new connection dialog and the first run; and off again.
  await page.locator('#newBtn').click();
  await shot('new');
  await page.locator('#by-code').click();
  await open.waitFor();
  await page.keyboard.press('Escape');
  await page.evaluate(() => showOnboarding());
  await shot('onboard');
  await page.locator('[data-ob="code"]').click();
  await open.waitFor();
  await page.keyboard.press('Escape');
  await page.locator('.switch:has(#code-connect)').click();
  assert.equal((await cmds('settings')).at(-1).settings.code_connect, false);
  assert.deepEqual(errors, []);
  await page.close();
  console.log(`PASS: ${lang} ${agent.slice(0, 7)}`);
}

try {
  await Promise.all([check('ko', 'Macintosh; Intel Mac OS X 14_0'), check('en', 'Macintosh; Intel Mac OS X 14_0'), check('ko', 'Windows NT 10.0; Win64; x64')]);
} finally {
  await browser.close();
  server.close();
}
