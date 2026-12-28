// A double-click opens a dialog once and leaves it alone: its second press belongs to the button
// that was there before, not to the dialog that has just appeared under the pointer.
// Run with node scripts/double-click-connect-e2e.mjs (optional CHROMIUM or ENGINE=webkit).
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

const engine = process.env.ENGINE || 'chromium';
const executablePath = engine === 'chromium' ? process.env.CHROMIUM : process.env.WEBKIT;
let browser;
try {
  browser = await playwright[engine].launch(executablePath ? { executablePath } : {});
  const page = await browser.newPage({ viewport: { width: 1024, height: 700 }, userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/537.36' });
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.addInitScript(() => {
    window.sent = [];
    window.askPassword = true;
    // The app answers a first connection by asking for the password, before a second press arrives.
    window.ipc = { postMessage: text => {
      const message = JSON.parse(text);
      sent.push(message);
      if (message.cmd === 'connect' && askPassword) setTimeout(() => itda.recv({ type: 'need_password', id: message.id }), 0);
    } };
  });
  await page.goto(`http://127.0.0.1:${server.address().port}/?lang=en`);
  const hosts = ['a', 'b', 'c'].map(id => ({ id, name: `Device ${id}`, host: `${id}.local`, os: 'linux', kind: '', user: '' }));
  await page.evaluate(hosts => itda.recv({ type: 'state', hosts, found: [], tailnet: {}, settings: { onboarded: true, theme: 'light', defaults: {} } }), hosts);

  const middle = async target => { const b = await target.boundingBox(); return [b.x + b.width / 2, b.y + b.height / 2]; };
  const press = async count => { await page.mouse.down({ clickCount: count }); await page.mouse.up({ clickCount: count }); };
  const doubleClick = async ([x, y]) => {
    await page.mouse.move(x, y);
    await press(1);
    await page.waitForTimeout(120);
    await press(2);
    await page.waitForTimeout(150);
  };
  const dialog = page.getByRole('dialog');
  const inside = async ([x, y]) => { const b = await dialog.boundingBox(); return x >= b.x && x <= b.x + b.width && y >= b.y && y <= b.y + b.height; };
  const commands = cmd => page.evaluate(cmd => sent.filter(m => m.cmd === cmd).length, cmd);
  const closed = async () => assert.equal(await dialog.count(), 0, 'the dialog did not close');

  const card = page.locator('.card[data-id="c"]');
  await card.hover();
  const connect = await middle(card.locator('button[data-act="connect"]'));
  await doubleClick(connect);
  assert.equal(await page.locator('[data-key="password"]').count(), 1, 'a double-click on Connect closed the sign-in it had just opened');
  assert(!await inside(connect), 'this device must be beside the dialog for the check to mean anything');
  assert.equal(await commands('connect'), 1, 'a double-click connected twice');

  // A press of its own beside the dialog still closes it.
  await page.waitForTimeout(600);
  await press(1);
  await closed();
  console.log(`PASS: ${engine} double-click on Connect keeps the sign-in open, a click beside it closes it`);

  const add = await middle(page.locator('#newBtn'));
  await doubleClick(add);
  assert.equal(await page.locator('[data-key="edit"]').count(), 1, 'a double-click on New connection closed the form it had just opened');
  assert(!await inside(add), 'the button must be beside the form for the check to mean anything');
  await page.keyboard.press('Escape');
  await closed();
  console.log(`PASS: ${engine} double-click on New connection keeps the form open`);

  // A click beside a form someone has typed in is likely meant to bring the window to the front.
  await page.locator('#newBtn').click();
  await page.locator('#f-host').fill('office-pc.example');
  await page.waitForTimeout(600);
  await page.mouse.click(8, 690);
  assert.equal(await page.locator('[data-key="edit"]').count(), 1, 'a click beside the form threw away the typed address');
  assert.equal(await page.locator('#f-host').inputValue(), 'office-pc.example');
  assert(await page.locator('#f-host').evaluate(el => el === document.activeElement), 'typing cannot go on after a click beside the form');
  await page.locator('[data-key="edit"] [data-x="cancel"]').click();
  await closed();
  await page.locator('#newBtn').click();
  await page.waitForTimeout(600);
  await page.mouse.click(8, 690);
  await closed();
  console.log(`PASS: ${engine} a click beside a form closes it only while nothing was typed`);

  // The second press may also fall on a button of the new dialog: it must not press it.
  await page.evaluate(() => { askPassword = false; });
  await card.hover();
  await card.locator('button[data-act="connect"]').click();
  const cancel = await middle(page.locator('[data-key="connecting"] [data-x="cancel"]'));
  await page.locator('[data-key="connecting"] [data-x="cancel"]').click();
  await closed();
  const cancelled = await commands('cancel');
  await page.waitForTimeout(600);
  await page.evaluate(([x, y]) => {
    const button = document.querySelector('.card[data-id="c"] button[data-act="connect"]');
    document.querySelector('.card[data-id="c"]').style.cssText = 'transform:none;overflow:visible;contain:none';
    document.querySelector('#content').append(button);
    button.dataset.id = 'c';
    button.style.cssText = `position:fixed;left:${x - 20}px;top:${y - 10}px;width:40px;height:20px;opacity:1;transform:none;z-index:5`;
  }, cancel);
  const before = await commands('connect');
  await doubleClick(cancel);
  assert.equal(await commands('connect'), before + 1, 'the moved Connect button was not pressed');
  assert.equal(await commands('cancel'), cancelled, 'the second press of a double-click cancelled the connection');
  assert.equal(await page.locator('[data-key="connecting"]').count(), 1);
  await page.waitForTimeout(600);
  await press(1);
  assert.equal(await commands('cancel'), cancelled + 1, 'Cancel stopped working');
  await closed();
  console.log(`PASS: ${engine} the second press does not reach a button of the new dialog`);

  assert.deepEqual(errors, []);
} finally {
  await browser?.close();
  server.close();
}
