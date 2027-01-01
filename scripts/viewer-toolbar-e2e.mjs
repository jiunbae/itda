// The connection window's toolbar with a mouse: idle, it is gone and takes no clicks (it lies over the
// remote computer's own menu bar); the grip at the top edge brings it back, and it stays while pointed at.
// A touch screen has nothing to point with, so there the idle bar stays faintly visible.
//   PLAYWRIGHT=/path/to/playwright/index.mjs CHROMIUM=/path/to/chrome node scripts/viewer-toolbar-e2e.mjs
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
const repo = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");
const pw = await import(process.env.PLAYWRIGHT ? pathToFileURL(process.env.PLAYWRIGHT).href : "playwright");
const assert = (c, m) => { if (!c) throw new Error(m); };
const server = http.createServer((req, res) => {
  const p = new URL(req.url, "http://x").pathname;
  if (p.startsWith("/api/")) { res.writeHead(401, { "Content-Type": "application/json" }); return res.end("{}"); }
  const file = ["web/viewer" + (p === "/" ? "/index.html" : p), "web" + p].map((f) => path.join(repo, f)).find((f) => fs.existsSync(f) && fs.statSync(f).isFile());
  if (!file) { res.writeHead(404); return res.end(); }
  let data = fs.readFileSync(file);
  if (p === "/viewer.js") data += "\nwindow.testTools = () => { $('#login') && ($('#login').hidden = true); $('#view').hidden = false; S.host = { id: 'a', label: 'Studio', os: 'mac', kind: 'vnc' }; renderTools(); dimToolsSoon(); }; window.testNoHost = () => { S.host = null; };";
  res.writeHead(200, { "Content-Type": file.endsWith(".js") ? "text/javascript" : file.endsWith(".css") ? "text/css" : "text/html" });
  res.end(data);
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const browser = await pw.chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
const failures = [];
const open = async (options) => {
  const page = await (await browser.newContext(options)).newPage();
  page.on("pageerror", (e) => failures.push(e.message));
  await page.goto(`http://127.0.0.1:${server.address().port}/?lang=en`);
  await page.waitForFunction(() => window.testTools);
  await page.evaluate(() => testTools());
  return page;
};
const state = (page) => page.evaluate(() => {
  const t = document.querySelector("#tools"), r = t.getBoundingClientRect();
  return { opacity: Number(getComputedStyle(t).opacity), under: !t.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2)) };
});
const until = async (page, want, message) => {
  for (let i = 0; i < 25; i++) { const s = await state(page); if (want(s)) return; await page.waitForTimeout(200); }
  throw new Error(`${message}: ${JSON.stringify(await state(page))}`);
};
const gone = (s) => s.opacity === 0 && s.under, shown = (s) => s.opacity === 1 && !s.under;
try {
  await Promise.all([(async () => {
    const page = await open({ viewport: { width: 1280, height: 800 } });
    await page.mouse.move(300, 500);
    assert(shown(await state(page)), "the bar isn't there at first");
    await until(page, gone, "the idle bar still covers the remote screen");
    await page.mouse.move(640, 30); await page.waitForTimeout(500);
    assert(gone(await state(page)), "pointing at the remote menu bar brought the toolbar back");
    await page.mouse.move(640, 5);
    await until(page, shown, "the grip didn't bring the bar back");
    await page.waitForTimeout(3500);
    assert((await state(page)).opacity === 1, "the bar went away with the mouse still on the grip");
    await page.mouse.move(640, 30); await page.waitForTimeout(3500);
    assert(shown(await state(page)), "the bar went away under the mouse");
    await page.mouse.move(300, 500);
    await until(page, gone, "the bar stayed after the mouse left");
    const full = page.locator('#tools [data-t="full"]');
    await page.evaluate(() => itdaFull(true));
    assert(await full.getAttribute("aria-label") === "Exit full screen", "in full screen the button still offers to enter it");
    const top = () => page.evaluate(() => document.querySelector("#tools").getBoundingClientRect().top);
    assert(await top() < 20, "a browser's full screen has no title bar to leave room for");
    await page.evaluate(() => document.body.classList.add("app"));
    assert(await top() > 64, "the Mac's menu bar and title bar cover the toolbar in full screen");
    await page.evaluate(() => document.body.classList.remove("app"));
    await page.evaluate(() => itdaFull(false));
    assert(await full.getAttribute("aria-label") === "Full screen", "the button didn't go back after full screen");
    await page.evaluate(() => { testNoHost(); itdaFull(true); });
    assert(!failures.length, `full screen before a connection: ${failures}`);
    await page.evaluate(() => testTools());
    await page.locator("#tools button").first().focus();
    await until(page, shown, "keyboard focus doesn't show the bar");
  })(), (async () => {
    const phone = await open({ viewport: { width: 390, height: 800 }, hasTouch: true, isMobile: true });
    await phone.waitForTimeout(4200);
    const s = await state(phone);
    assert(s.opacity > 0.2 && s.opacity < 0.4 && !s.under, `the idle bar of a touch screen: ${JSON.stringify(s)}`);
  })()]);
  console.log("PASS: the idle toolbar leaves the remote screen free, the grip and the keyboard bring it back, and touch screens keep it");
} finally { await browser.close(); server.close(); }
