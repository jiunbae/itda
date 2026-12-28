// The phone web viewer (web/viewer) against a fixture gateway API and a fake WebSocket that
// closes with the gateway's close codes: sign-in copy, PIN lockout, an expired session,
// fixing a failed login from the error card, and the toolbar at phone width.
//   PLAYWRIGHT=/path/to/playwright/index.mjs CHROMIUM=/path/to/chrome node scripts/viewer-phone-e2e.mjs
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
const repo = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");
const pw = await import(process.env.PLAYWRIGHT ? pathToFileURL(process.env.PLAYWRIGHT).href : "playwright");
const shots = process.env.SCREENSHOT_DIR;
if (shots) fs.mkdirSync(shots, { recursive: true });
const assert = (c, m) => { if (!c) throw new Error(m); };

// The gateway's state: one session, wrong PINs (the 5th says how long the pause is, then 429), saved devices.
const st = { authed: false, wrong: 0, edits: [], holdMe: false, held: [], hosts: [
  { id: "mom", label: "엄마의 iMac", host: "mom-imac.local", user: "younghee", own_user: "younghee", os: "mac", kind: "vnc", has_pw: true, account: "" },
  { id: "pc", label: "거실 PC", host: "192.168.0.40", os: "windows", kind: "vnc", has_pw: false, account: "" },
  { id: "lab", label: "연구실 Mac", host: "third-floor-lab-computer.local", user: "kim", os: "mac", kind: "vnc", has_pw: true, account: "a1" },
], accounts: [{ id: "a1", name: "회사 계정", user: "kim", has_pw: true, uses: 2 }] };
const json = (res, code, body) => { res.writeHead(code, { "Content-Type": "application/json" }); res.end(JSON.stringify(body)); };
const body = (req) => new Promise((r) => { let b = ""; req.on("data", (d) => (b += d)); req.on("end", () => r(JSON.parse(b || "{}"))); });
const server = http.createServer(async (req, res) => {
  const p = new URL(req.url, "http://x").pathname;
  if (p === "/api/me") st.me = (st.me || 0) + 1;
  if (st.offline) return res.destroy(); // the computer running Itda is asleep or gone
  if (p === "/api/me" && st.holdMe) {
    st.held.push(res);
    st.onHold?.();
    return;
  }
  if (p === "/api/me") return json(res, st.authed ? 200 : 401, {
    ok: st.authed, local: false, secure: req.headers["x-forwarded-proto"] === "https",
  });
  if (p === "/api/login") {
    const { pin } = await body(req);
    if (st.wrong >= 5) return json(res, 429, { error: "잠시 후 다시 시도하세요 (PIN을 여러 번 틀렸습니다)", retry_after: 120 });
    if (pin === "123456") { st.authed = true; st.wrong = 0; return json(res, 200, { ok: true }); }
    st.wrong++;
    return json(res, 401, { error: "PIN이 맞지 않습니다", ...(st.wrong >= 5 && { retry_after: 120 }) });
  }
  if (p === "/api/logout") { st.authed = false; return json(res, 200, {}); }
  if (p.startsWith("/api/") && !st.authed) return json(res, 401, { error: "로그인이 필요합니다" });
  if (p === "/api/hosts") return json(res, 200, st.hosts);
  if (p === "/api/accounts") return st.restricted ? json(res, 403, { code: "srv.readOnlyBook" }) : json(res, 200, st.accounts);
  if (p === "/api/nearby") return json(res, 200, []);
  if (p === "/api/edit") {
    const b = await body(req);
    st.edits.push(b);
    return json(res, 200, { id: b.id, hosts: st.hosts, accounts: st.accounts });
  }
  const file = p === "/home/" ? "web/index.html" : p.startsWith("/home/") ? `web/${p.slice(6)}` : p === "/" ? "web/viewer/index.html" : p === "/icon.svg" ? "assets/itda.svg" : p.startsWith("/hp-setup") || p === "/i18n.js" || p.startsWith("/locales/") ? `web${p}` : `web/viewer${p}`;
  try {
    const type = file.endsWith(".js") ? "text/javascript" : file.endsWith(".css") ? "text/css" : file.endsWith(".svg") ? "image/svg+xml" : "text/html";
    let data = fs.readFileSync(path.join(repo, file));
    if (file === "web/viewer/viewer.js") data += "\nwindow.testNotice = toast;"; // (it's a module)
    res.writeHead(200, { "Content-Type": type });
    res.end(data);
  } catch { res.writeHead(404); res.end(); }
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}/`;

let browser;
try {
  browser = process.env.WEBKIT
    ? await pw.webkit.launch()
    : await pw.chromium.launch(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {});
  const ctx = await browser.newContext({locale:'ko-KR',
    viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, isMobile: true, hasTouch: true,
    userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
  });
  // A WebSocket that never opens and closes with window.closeCode (the gateway's codes).
  await ctx.addInitScript(() => {
    window.closeCode = 4010;
    window.wsUrls = [];
    window.WebSocket = class extends EventTarget {
      constructor(u) {
        super(); window.wsUrls.push(u); this.url = u; this.readyState = 0; this.binaryType = "arraybuffer"; this.protocol = "binary";
        this.onopen = this.onclose = this.onerror = this.onmessage = null;
        setTimeout(() => { this.readyState = 3; const e = new CloseEvent("close", { code: window.closeCode, reason: window.closeReason || "" }); this.onclose?.(e); this.dispatchEvent(e); }, window.closeDelay || 150);
      }
      send() {} close() {}
    };
  });
  const page = await ctx.newPage();
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  const text = (s) => page.locator(s).innerText();
  const shot = (n) => shots && page.screenshot({ path: path.join(shots, `${n}.png`) });

  await page.goto(base);
  await page.waitForSelector("#login:not([hidden])");
  const loginFits = () => page.evaluate(() => {
    const card = document.querySelector(".login-card").getBoundingClientRect();
    const pin = document.querySelector("#pin").getBoundingClientRect();
    return card.left >= 0 && card.right <= innerWidth && pin.left >= 0 && pin.right <= innerWidth;
  });
  assert(await loginFits(), "Login card or PIN input overflows the initial viewport");
  await page.setViewportSize({ width: 320, height: 568 });
  assert(await loginFits(), "Login card or PIN input overflows a narrow viewport");
  await page.setViewportSize({ width: 390, height: 844 });
  const viewport = await page.evaluate(() => document.querySelector("meta[name=viewport]").content);
  assert(!/user-scalable|maximum-scale/.test(viewport), `pinch zoom stays allowed: ${viewport}`);
  const login = await text("#login");
  assert(/공유/.test(login) && /Mac 또는 Windows PC/.test(login), `login names the Share page on Mac or PC: ${login}`);
  assert(!/다른 기기에서 보기|Windows PC의 Itda 설정/.test(login), "no Windows-only settings path");
  assert(await page.locator("#loginNote").isHidden(), "no expiry note on a first visit");
  await shot("01-login");

  assert(await page.locator("#loginTransport").isVisible(), "plain HTTP login has no transport warning");
  assert((await text("#loginTransport")).includes("암호화되지 않은 연결"), "HTTP warning is not localized");
  const proxied = await browser.newPage({ extraHTTPHeaders: { "X-Forwarded-Proto": "https" } });
  await proxied.goto(base);
  await proxied.waitForSelector("#login:not([hidden])");
  assert(await proxied.locator("#loginTransport").isHidden(), "the trusted HTTPS proxy still shows an HTTP warning");
  await proxied.close();

  const home = await browser.newPage({ locale: "en-US" });
  await home.addInitScript(() => { window.ipc = { postMessage() {} }; });
  await home.goto(`${base}home/?lang=en`);
  await home.evaluate(() => {
    itda.recv({ type: "state", hosts: [], settings: { onboarded: true, web: { on: true, port: 8780 } } });
    go("share");
  });
  const lanQr = '<svg data-test-qr="lan"></svg>', httpsQr = '<svg data-test-qr="https"></svg>';
  const ts = { https: true, serving: false, url: "http://pc.example.ts.net:8780/", qr: '<svg data-test-qr="tailnet-http"></svg>' };
  const report = (tailscale, error = "", urls = [{ url: "http://192.0.2.9:8780/", kind: "lan" }], qr = lanQr) =>
    home.evaluate(([tailscale, tailscale_error, urls, qr]) => itda.recv({
      type: "web", running: true, pin: "123456", urls, qr, tailscale, tailscale_error,
    }), [tailscale, error, urls, qr]);
  const shownQr = () => home.locator(".qr svg").getAttribute("data-test-qr");
  const transport = () => home.locator(".qr-transport").innerText();
  const status = () => home.locator(".qr-serve-status").innerText();
  await report(null);
  assert(await home.locator(".qr-serve-status").count() === 0, "LAN-only sharing should hide Tailscale status");
  assert(await shownQr() === "lan" && /Same Wi-Fi only.*not encrypted/.test(await transport()), "LAN-only sharing is not clearly labeled");
  await report(ts);
  assert(await shownQr() === "lan" && /HTTPS is stopped/.test(await status()), "stopped Serve should leave the LAN QR available");
  await report(ts, "Fixture Serve failure");
  assert(await shownQr() === "lan" && /HTTPS failed.*Fixture Serve failure/.test(await status()), "Serve failure is missing beside the LAN QR");
  await report(null, "Fixture Serve failure");
  assert(/HTTPS failed.*Fixture Serve failure/.test(await status()), "Serve failure disappeared when Tailscale went offline");
  const ready = { ...ts, serving: true, url: "https://pc.example.ts.net/", qr: httpsQr };
  await report(ready, "Fixture Serve failure");
  assert(!(await status()).includes("Fixture Serve failure"), "ready Serve still shows a stale failure");
  assert(await shownQr() === "https" && /HTTPS is ready/.test(await status()) && /encrypted/.test(await transport()), "ready Serve did not make HTTPS the first QR");
  assert(await home.locator(".web-panel .url").first().innerText() === ready.url, "HTTPS address should appear first");
  await home.getByRole("button", { name: "LAN HTTP", exact: true }).click();
  assert(await shownQr() === "lan" && /not encrypted/.test(await transport()), "manual LAN access was lost while HTTPS is ready");
  await home.getByRole("button", { name: "Tailscale HTTPS", exact: true }).click();
  await report(ts);
  assert(await shownQr() === "lan" && /HTTPS is stopped/.test(await status()), "stopping an active HTTPS QR did not fall back to LAN");
  await home.getByRole("button", { name: "Tailscale HTTP", exact: true }).click();
  assert(await shownQr() === "tailnet-http" && /Tailscale only.*not encrypted/.test(await transport()), "Tailscale HTTP fallback is mislabeled");
  await report(null, "", [{ url: "http://100.64.1.2:8780/", kind: "tailscale" }]);
  assert(/Tailscale only.*not encrypted/.test(await transport()), "tailnet-only IP was labeled as a LAN QR");
  // Signed-in browsers: what kind, from where, returning or not; sign one or all out.
  await home.evaluate(() => { window.sent = []; window.ipc = { postMessage: (m) => window.sent.push(JSON.parse(m)) }; });
  const browsersList = [
    { id: "s1", agent: "iPhone · Safari", source: "192.0.2.21", known: true, signed_in: 1780000000, last_seen: 1780000600, viewing: 1 },
    { id: "s2", agent: "Android · Chrome", source: "member@example.test", known: false, expired: true, signed_in: 1780000100, last_seen: 1780000200, viewing: 1 },
  ];
  await home.evaluate((sessions) => itda.recv({ type: "web_sessions", sessions }), browsersList);
  const sessionRows = home.locator(".web-session");
  assert(await sessionRows.count() === 2, "signed-in browsers are not listed");
  const first = await sessionRows.first().innerText();
  assert(/iPhone · Safari/.test(first) && /Returning browser/.test(first) && /Viewing 1/.test(first) && /192\.0\.2\.21/.test(first), `browser row: ${first}`);
  assert(!(await home.locator(".web-sessions").innerText()).includes("itda="), "a token reached the Sharing page");
  assert(/Session ended · screen open/.test(await sessionRows.nth(1).innerText()), "a viewer outliving its session is not marked");
  await home.getByRole("button", { name: "Sign out iPhone · Safari", exact: true }).click();
  assert(JSON.stringify(await home.evaluate(() => sent.filter(m => m.cmd === "web_revoke"))) === JSON.stringify([{ cmd: "web_revoke", session: "s1" }]), "sign-out did not name that browser");
  await home.evaluate((sessions) => itda.recv({ type: "web_sessions", sessions }), browsersList.slice(1));
  assert(await sessionRows.count() === 1 && await home.getByRole("button", { name: "Sign out all", exact: true }).count() === 0, "list did not follow the sign-out");
  await home.evaluate((sessions) => itda.recv({ type: "web_sessions", sessions }), browsersList);
  await home.getByRole("button", { name: "Sign out all", exact: true }).click();
  await home.locator("#modals .dialog .btn.danger, #modals .dialog [data-x=ok]").last().click();
  assert(await home.evaluate(() => sent.some(m => m.cmd === "web_revoke_all")), "sign out all was not sent");
  await home.evaluate(() => itda.recv({ type: "web_sessions", sessions: [] }));
  assert(/No browser is signed in/.test(await home.locator(".web-sessions").innerText()), "empty list is not explained");
  await home.close();

  // Wrong PIN: says how to check it and the limit; then the lockout counts down and blocks.
  await page.fill("#pin", "111111");
  await page.locator("#loginForm button").tap();
  await page.waitForFunction(() => document.querySelector("#loginError").textContent.length > 0);
  assert(/공유 페이지/.test(await text("#loginError")) && /5번 틀리면 1분/.test(await text("#loginError")), "wrong-PIN advice");
  assert(await page.inputValue("#pin") === "", "a wrong PIN is cleared so the next one fits the 6-digit field");
  // The 5th wrong PIN starts the pause, and the page says so at once.
  for (let i = 0; i < 4; i++) {
    await page.fill("#pin", "222222");
    await Promise.all([page.waitForResponse((r) => r.url().endsWith("/api/login")), page.locator("#loginForm button").tap()]);
  }
  await page.waitForFunction(() => /초 뒤/.test(document.querySelector("#loginError").textContent), null, { timeout: 5000 });
  const locked = await text("#loginError");
  const seconds = Number(locked.match(/(\d+)초 뒤/)?.[1]);
  assert(seconds > 60 && seconds <= 120, `lockout uses the gateway countdown: ${locked}`);
  assert(await page.locator("#loginForm button").isDisabled(), "sign-in button waits out the lockout");
  await shot("02-locked");
  // Fast-forward the lockout: the button comes back with no extra request.
  const before = st.wrong;
  await page.evaluate(() => { const n = Date.now; Date.now = () => n() + 121000; });
  await page.waitForFunction(() => !document.querySelector("#loginForm button").disabled, null, { timeout: 3000 });
  assert(/다시 입력할 수 있습니다/.test(await text("#loginError")) && st.wrong === before, "lockout ends on time");
  // A page opened during the pause learns of it from the refusal.
  await page.evaluate(() => location.reload());
  await page.waitForSelector("#login:not([hidden])");
  await page.fill("#pin", "123456");
  await page.locator("#loginForm button").tap();
  await page.waitForFunction(() => /초 뒤/.test(document.querySelector("#loginError").textContent), null, { timeout: 5000 });
  await page.evaluate(() => location.reload());
  st.wrong = 0;
  await page.waitForSelector("#login:not([hidden])");
  await page.fill("#pin", "123456");
  await page.locator("#loginForm button").tap();
  await page.waitForSelector("#list:not([hidden])");

  // List: touch targets and the full "needs a password" line.
  const small = await page.evaluate(() => [...document.querySelectorAll("#list button")].filter((b) => b.offsetParent)
    .map((b) => { const r = b.getBoundingClientRect(); return [b.getAttribute("aria-label") || b.textContent.trim().slice(0, 12), Math.round(r.width), Math.round(r.height)]; })
    .filter(([, w, h]) => w < 44 || h < 44));
  assert(!small.length, `list touch targets under 44px: ${JSON.stringify(small)}`);
  const warn = await page.locator(".host[data-id=pc] .warn").evaluate((e) => [e.scrollWidth, e.clientWidth, e.textContent]);
  assert(warn[0] <= warn[1], `password line fits: ${JSON.stringify(warn)}`);
  // A long address ends in an ellipsis inside its card instead of being cut mid-letter.
  const address = await page.locator('.host[data-id="lab"] .meta span').first().evaluate((e) => {
    const own = e.querySelector("i") || e, r = own.getBoundingClientRect(), card = e.closest(".host").getBoundingClientRect(), css = getComputedStyle(own);
    return { long: own.scrollWidth > own.clientWidth, inside: r.right <= card.right, ellipsis: css.textOverflow === "ellipsis" && !css.display.includes("flex") };
  });
  assert(address.long && address.inside && address.ellipsis, `long address on a phone card: ${JSON.stringify(address)}`);
  await shot("03-list");

  // The gateway cannot offer trust confirmation on a phone.
  await page.evaluate(() => { window.closeCode = 4026; });
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForFunction(() => document.querySelector("#status").textContent.includes("Itda 앱에서 지문을 확인한 뒤"));
  assert(!/키가 바뀌었습니다/.test(await text("#status")), "a first SSH connection was described as a changed key");
  await page.locator("#status [data-a=list]").tap();
  await page.waitForSelector("#list:not([hidden])");
  await page.evaluate(() => { window.closeCode = 4010; });

  // A Mac login failure: Mac-specific advice and a primary fix route into the editor,
  // which never shows the saved password; saving reconnects.
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForSelector("#status [data-a=fix]");
  const card = await text("#status");
  assert(/Mac 로그인에 실패/.test(card) && /Apple ID 아님/.test(card), `Mac advice: ${card}`);
  assert(await page.locator("#status [data-a=fix]").evaluate((b) => b.classList.contains("go")), "fixing is the primary action");
  assert(/같은 정보로 다시/.test(await text("#status [data-a=retry]")), "retry says it reuses the saved login");
  await shot("04-auth-failed");
  // A phone held sideways, as low as it gets: every part of the card can be reached.
  await page.setViewportSize({ width: 667, height: 240 });
  const reach = await page.evaluate(() => {
    const st = document.querySelector("#status"), top = () => st.querySelector("h2").getBoundingClientRect().top;
    st.scrollTop = 0;
    const first = top();
    st.scrollTop = 1e5;
    return { first, last: Math.max(...[...st.querySelectorAll("button")].map((b) => b.getBoundingClientRect().bottom)), high: innerHeight };
  });
  assert(reach.first >= 0 && reach.last <= reach.high, `a tall card is cut off on a low screen: ${JSON.stringify(reach)}`);
  await page.setViewportSize({ width: 390, height: 844 });
  // A long notice uses a phone's width, stays long enough to read, and taps go through it.
  const notice = await page.evaluate(() => {
    const real = window.setTimeout, stays = [];
    window.setTimeout = (f, ms, ...a) => (stays.push(ms), real(f, ms, ...a));
    try { testNotice("연결됨"); testNotice(T("viewer.hp.otherUserNamed", { user: "minji" })); } finally { window.setTimeout = real; }
    const r = document.querySelector("#toast").getBoundingClientRect();
    const under = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
    const out = { stays, left: r.left, right: innerWidth - r.right, width: r.width, through: !under?.closest("#toast") };
    document.querySelector("#toast").hidden = true;
    return out;
  });
  assert(notice.width > 340 && notice.left >= 15 && notice.right >= 15, `a long notice is squeezed: ${JSON.stringify(notice)}`);
  assert(notice.stays[0] === 2600 && notice.stays[1] >= 5000 && notice.stays[1] <= 8000, `how long notices stay: ${notice.stays}`);
  assert(notice.through, "a notice takes the taps meant for the screen");
  await page.locator("#status [data-a=fix]").tap();
  await page.waitForSelector("#editor:not([hidden])");
  const pass = await page.locator("#edForm [name=password]").evaluate((i) => [i.type, i.value, i.placeholder]);
  assert(pass[0] === "password" && pass[1] === "" && /저장됨/.test(pass[2]), `saved password not shown: ${JSON.stringify(pass)}`);
  assert(/새 암호를 넣고 저장하면 바로 다시 연결/.test(await text("#edForm")), "editor says saving reconnects");
  await shot("05-fix-editor");
  const sockets = await page.evaluate(() => window.wsUrls.length);
  await page.fill("#edForm [name=password]", "new-secret");
  await page.locator("#edForm button[type=submit]").tap();
  await page.waitForFunction((n) => window.wsUrls.length > n, sockets);
  const saved = st.edits.at(-1);
  assert(saved.cmd === "save_host" && saved.id === "mom" && saved.password === "new-secret", `saved: ${JSON.stringify(saved)}`);
  await page.waitForSelector("#status [data-a=list]");
  await page.locator("#status [data-a=list]").tap();
  await page.waitForSelector("#list:not([hidden])");

  // A device on a shared account: the fix opens that account and says who else uses it.
  await page.locator(".host[data-id=lab] .open").tap();
  await page.waitForSelector("#status [data-a=fix]");
  assert(/계정 고치기/.test(await text("#status [data-a=fix]")) && /2대/.test(await text("#status")), "shared account route");
  await page.locator("#status [data-a=fix]").tap();
  await page.waitForSelector("#edTitle");
  assert((await text("#edTitle")) === "계정 편집", "account editor");
  await page.locator("[data-a=cancel]").tap();
  assert(await page.locator("#status").isVisible(), "cancel keeps the error card");
  await page.locator("#status [data-a=list]").tap();

  // Refused (not a login problem): no fix route, retry stays primary.
  await page.evaluate(() => (window.closeCode = 4012));
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForSelector("#status [data-a=retry]");
  assert(!(await page.locator("#status [data-a=fix]").count()) && /Mac이 연결을 거부/.test(await text("#status")), "refused card");

  // A dropped connection shows its card at once, without waiting on the session check; a
  // late answer to that check touches neither the next connection nor the list.
  const until = async (f) => { for (let i = 0; i < 100 && !f(); i++) await page.waitForTimeout(50); assert(f(), "fixture state"); };
  const release = async (code) => {
    const answered = page.waitForResponse((r) => r.url().endsWith("/api/me"));
    st.holdMe = false;
    for (const res of st.held.splice(0)) json(res, code, { ok: code === 200 });
    // (Leaving the screen cancels its check, so the browser may never take this answer.)
    await Promise.race([answered, page.waitForTimeout(500)]);
    await page.waitForTimeout(100); // the viewer's handling of that answer
  };
  st.holdMe = true;
  await page.evaluate(() => (window.closeCode = 1006));
  await page.locator("#status [data-a=list]").tap();
  await page.waitForSelector("#list:not([hidden])");
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForFunction(() => /연결이 끊겼습니다/.test(document.querySelector("#status").textContent), null, { timeout: 3000 });
  await until(() => st.held.length === 1);
  await page.locator("#status [data-a=list]").tap();
  await page.evaluate(() => (window.closeCode = 4012));
  await page.locator(".host[data-id=lab] .open").tap();
  await page.waitForSelector("#status [data-a=retry]");
  await release(401);
  assert(/Mac이 연결을 거부/.test(await text("#status")) && (await page.locator("#view").isVisible()), "late answer ignored by the next connection");
  await page.locator("#status [data-a=list]").tap();
  st.holdMe = true;
  await page.evaluate(() => (window.closeCode = 1006));
  await page.waitForSelector("#list:not([hidden])");
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForFunction(() => /연결이 끊겼습니다/.test(document.querySelector("#status").textContent), null, { timeout: 3000 });
  await until(() => st.held.length === 1);
  await page.locator("#status [data-a=list]").tap();
  await page.waitForSelector("#list:not([hidden])");
  await page.locator(".host[data-id=mom] [data-edit]").tap();
  await page.fill("#edForm [name=name]", "편집 중");
  await release(401);
  assert(await page.locator("#editor").isVisible() && (await page.inputValue("#edForm [name=name]")) === "편집 중", "late answer ignored on the list");
  await page.locator("[data-a=cancel]").tap();
  await page.evaluate(() => (window.closeCode = 4012));
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForSelector("#status [data-a=retry]");

  // Toolbar at 390px: every control on screen, labelled, 44px or more.
  const tools = await page.evaluate(() => [...document.querySelectorAll("#tools button")].map((b) => {
    const r = b.getBoundingClientRect();
    return { t: b.dataset.t, l: Math.round(r.left), r: Math.round(r.right), w: Math.round(r.width), h: Math.round(r.height), label: b.textContent.trim() };
  }));
  for (const b of tools) {
    assert(b.l >= 0 && b.r <= 390, `toolbar button on screen: ${JSON.stringify(b)}`);
    assert(b.w >= 44 && b.h >= 44, `toolbar target: ${JSON.stringify(b)}`);
    assert(b.label, `toolbar button has a visible name: ${JSON.stringify(b)}`);
  }
  await page.locator("#tools [data-t=keys]").tap();
  const gap = await page.evaluate(() => document.querySelector("#sheet").getBoundingClientRect().top - document.querySelector("#tools").getBoundingClientRect().bottom);
  assert(gap >= 0, `sheet opens below the toolbar (${gap})`);
  await shot("06-tools");
  await page.locator("#tools [data-t=keys]").tap();

  // The session ends (12 h, new PIN, Itda restarted): back to sign-in with the reason.
  st.authed = false;
  await page.evaluate(() => (window.closeCode = 1006));
  await page.locator("#tools [data-t=back]").tap();
  await page.waitForSelector("#login:not([hidden])");
  assert(/다시 PIN을 넣어야/.test(await text("#loginNote")) && /12시간/.test(await text("#loginNote")), "expiry is explained");
  await shot("07-expired");
  // Logging out on purpose shows no expiry note.
  st.authed = true;
  await page.fill("#pin", "123456");
  await page.locator("#loginForm button").tap();
  await page.waitForSelector("#list:not([hidden])");
  await page.locator("#logout").tap();
  await page.waitForSelector("#login:not([hidden])");
  assert(await page.locator("#loginNote").isHidden(), "no expiry note after logging out");

  // Signed out from the app's Sharing page while viewing: the viewer drops (its socket is
  // closed with no code) and the browser lands on sign-in, with the reason.
  st.authed = true;
  await page.fill("#pin", "123456");
  await page.locator("#loginForm button").tap();
  await page.waitForSelector("#list:not([hidden])");
  await page.evaluate(() => { window.closeCode = 1006; window.closeReason = ""; });
  await page.locator(".host[data-id=mom] .open").tap();
  st.authed = false;
  await page.waitForSelector("#login:not([hidden])", { timeout: 10000 });
  assert(/다시 PIN을 넣어야/.test(await text("#loginNote")), "a signed-out browser is not told to sign in again");

  // The computer running Itda goes to sleep while viewing: the phone says what happened and
  // what to do, keeps trying, and reopens the screen once it's back, still signed in.
  st.authed = true;
  await page.reload();
  await page.waitForSelector("#list:not([hidden])");
  await page.evaluate(() => { window.closeCode = 1006; window.closeReason = ""; });
  st.offline = true;
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForFunction(() => /닿지 않습니다/.test(document.querySelector("#status h2")?.textContent || ""), null, { timeout: 15000 });
  const away = await text("#status");
  assert(/잠자기/.test(away) && /Itda가 종료/.test(away) && /다른 네트워크/.test(away) && /초 뒤 다시 시도/.test(away), `host-away message: ${away}`);
  const opened = await page.evaluate(() => wsUrls.length);
  const visibility = (hidden) => page.evaluate(value => {
    Object.defineProperty(document, "hidden", { configurable: true, get: () => value });
    document.dispatchEvent(new Event("visibilitychange"));
  }, hidden);
  // Hold the healthy response until the browser has been backgrounded.
  st.offline = false;
  st.holdMe = true;
  const arrival = new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("Recovery check did not reach the fixture")), 5000);
    st.onHold = () => {
      clearTimeout(timeout);
      st.onHold = null;
      resolve();
    };
  });
  await Promise.all([arrival, page.evaluate(() => {
    const fetchGateway = window.fetch;
    window.fetch = async (...args) => {
      const response = await fetchGateway(...args);
      if (args[0] === "/api/me") {
        window.recoveryReplyReceived = true;
        window.fetch = fetchGateway;
      }
      return response;
    };
    dispatchEvent(new Event("online"));
  })]);
  await visibility(true);
  st.holdMe = false;
  for (const res of st.held.splice(0)) json(res, 200, { ok: true });
  await page.waitForFunction(() => window.recoveryReplyReceived);
  assert(await page.evaluate(() => wsUrls.length) === opened, "a pending recovery response reopened a hidden viewer");
  await visibility(false);
  await page.waitForFunction((n) => wsUrls.length > n, opened, { timeout: 20000 });
  assert(await page.locator("#login").isHidden(), "coming back lost the signed-in session");
  // It reopened; the fixture's socket drops again with the computer answering: a device drop.
  await page.waitForFunction(() => /그 기기와의 연결이 끊겼습니다/.test(document.querySelector("#status")?.textContent || ""), null, { timeout: 15000 });
  // One recovery owner. Repeated "online" events while a check is running don't add one.
  st.holdMe = true;
  const heldBefore = st.held.length;
  await page.evaluate(() => { dispatchEvent(new Event("online")); dispatchEvent(new Event("online")); dispatchEvent(new Event("online")); });
  await page.waitForTimeout(300);
  assert(st.held.length - heldBefore === 1, `online events stacked checks: ${st.held.length - heldBefore}`);
  // A manual retry owns a new connection even while the old gateway check is held.
  // If its socket drops, it must run its own recovery check.
  const isGatewayCheck = (request) => new URL(request.url()).pathname === "/api/me";
  const [cancelled, fresh] = await Promise.all([
    page.waitForEvent("requestfailed", { predicate: isGatewayCheck, timeout: 4000 }),
    page.waitForRequest(isGatewayCheck, { timeout: 4000 }),
    page.locator("#status [data-a=retry]").tap(),
  ]);
  assert(cancelled !== fresh, "manual retry did not replace the previous recovery request");
  st.holdMe = false;
  for (const res of st.held.splice(0)) if (!res.destroyed) json(res, 200, { ok: true });
  await page.waitForFunction(() => /2초 뒤 다시 시도/.test(document.querySelector("#status")?.textContent || ""));
  // Hidden: nothing more happens. Visible again: exactly one check.
  await visibility(true);
  const [hiddenMe, hiddenWs] = [st.me, await page.evaluate(() => wsUrls.length)];
  await page.waitForTimeout(5000);
  assert(st.me === hiddenMe && await page.evaluate(() => wsUrls.length) === hiddenWs, "a hidden page kept checking or reconnecting");
  await page.evaluate(() => { Object.defineProperty(document, "hidden", { configurable: true, get: () => false }); document.dispatchEvent(new Event("visibilitychange")); document.dispatchEvent(new Event("visibilitychange")); });
  await page.waitForTimeout(600);
  assert(st.me === hiddenMe + 1, `becoming visible did not check exactly once: ${st.me - hiddenMe}`);
  // Signed out meanwhile: sign-in, and no more requests after that.
  st.authed = false;
  await page.waitForSelector("#login:not([hidden])", { timeout: 45000 });
  const [afterMe, afterWs] = [st.me, await page.evaluate(() => wsUrls.length)];
  await page.waitForTimeout(5000);
  assert(st.me === afterMe && await page.evaluate(() => wsUrls.length) === afterWs, "requests went on after a 401");
  st.authed = true;
  await page.fill("#pin", "123456");
  await page.locator("#loginForm button").tap();
  await page.waitForSelector("#list:not([hidden])");
  // A working connection resets the wait: after two drops (2 s, then 4 s) the screen connects
  // for real; the drop after that waits 2 s again.
  await page.evaluate(() => { window.closeCode = 1006; window.closeDelay = 0; });
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForFunction(() => /2초 뒤 다시 시도/.test(document.querySelector("#status")?.textContent || ""), null, { timeout: 10000 });
  // (Not up yet when tried again: no answer isn't the end of it, as on the first try.)
  await page.evaluate(() => { window.closeCode = 4013; });
  await page.waitForFunction(() => /4초 뒤 다시 시도/.test(document.querySelector("#status")?.textContent || ""), null, { timeout: 10000 });
  assert(/Mac이 응답하지 않습니다/.test(await text("#status")) && /켜져 있고/.test(await text("#status")), `still trying, but not what to check: ${await text("#status")}`);
  await page.evaluate(() => { window.closeCode = 1006; });
  // (The viewer's noVNC instance is told it connected, as a working session would be.)
  await page.evaluate(() => {
    window.closeDelay = 2500;
    const Base = window.RFB;
    window.RFB = class extends Base { constructor(...a) { super(...a); window.lastRfb = this; } };
  });
  await page.waitForFunction(() => window.lastRfb, null, { timeout: 15000 });
  await page.evaluate(() => window.lastRfb.dispatchEvent(new Event("connect")));
  await page.waitForFunction(() => /연결했습니다/.test(document.querySelector("#toast")?.textContent || ""), null, { timeout: 5000 });
  await page.evaluate(() => { window.closeDelay = 0; });
  await page.waitForFunction(() => /2초 뒤 다시 시도/.test(document.querySelector("#status")?.textContent || ""), null, { timeout: 10000 });
  // A login the device refuses on the way back does end it.
  await page.evaluate(() => { window.closeCode = 4010; });
  await page.waitForSelector("#status [data-a=fix]", { timeout: 10000 });
  await page.evaluate(() => { window.closeCode = 4012; });
  await page.locator("#status [data-a=list]").tap();
  await page.waitForSelector("#list:not([hidden])");

  // Sharing turned off on the PC being watched: said while it keeps trying, not only "the
  // connection dropped". And the list it leaves empty says why.
  const allHosts = st.hosts;
  st.authed = true;
  st.hosts = [{ id: "this-pc", this: true, label: "거실 PC (이 PC)", host: "PC", os: "windows", kind: "vnc", has_pw: true }];
  await page.reload();
  await page.waitForSelector("#list:not([hidden])");
  assert(await page.locator("#hosts .none").count() === 0, "a list with a device called empty");
  await page.evaluate(() => { window.closeCode = 1006; window.closeDelay = 0; });
  await page.locator(".host[data-id=this-pc] .open").tap();
  await page.waitForFunction(() => /2초 뒤 다시 시도/.test(document.querySelector("#status")?.textContent || ""), null, { timeout: 10000 });
  await page.evaluate(() => { window.closeCode = 4012; });
  await page.waitForFunction(() => /4초 뒤 다시 시도/.test(document.querySelector("#status")?.textContent || ""), null, { timeout: 10000 });
  assert(/‘이 PC 공유’가 켜져 있는지/.test(await text("#status")), `sharing turned off isn't hinted at: ${await text("#status")}`);
  await shot("08-sharing-off");
  st.hosts = [];
  await page.locator("#status [data-a=list]").tap();
  await page.reload();
  await page.waitForSelector("#list:not([hidden])");
  assert(/이 PC 공유/.test(await text("#hosts .none")), "an empty list says nothing");
  await shot("09-empty-list");
  st.hosts = allHosts;

  const fingerprint = "ab".repeat(32);
  st.hosts.push({ id: "rdp", label: "RDP fixture", host: "rdp.example", user: "alex", os: "windows", kind: "rdp", has_pw: true });
  st.authed = true;
  await page.reload();
  await page.waitForSelector("#list:not([hidden])");
  await page.evaluate((key) => { window.closeCode = 4035; window.closeReason = key; }, fingerprint);
  await page.locator(".host[data-id=rdp] .open").tap();
  await page.waitForSelector("[data-a=confirm-rdp-key]");
  assert(await text(".rdp-fingerprint") === fingerprint, "shows the exact observed fingerprint");
  assert(await page.evaluate(() => !wsUrls.at(-1).includes("rdp_key=")), "first connection should wait for a confirmation");
  await page.evaluate(() => { window.closeCode = 4037; window.closeReason = ""; });
  await page.locator("[data-a=confirm-rdp-key]").tap();
  await page.waitForFunction((key) => new URL(wsUrls.at(-1)).searchParams.get("rdp_key") === key, fingerprint);
  await page.waitForFunction(() => document.querySelector("#status h2")?.textContent.includes("키가 바뀌었습니다"));
  assert(await page.locator("[data-a=confirm-rdp-key]").count() === 0, "a changed key could be overwritten");
  await page.locator("#status [data-a=list]").tap();

  // A Remote Desktop session ended on purpose (signed out, taken over, ended by the PC) stays
  // ended: signing in again on its own would undo that. In the browser and in the app window.
  await page.waitForSelector("#list:not([hidden])");
  for (const [code, why] of [[4040, /로그아웃/], [4041, /다른 기기/], [4042, /시간 제한/]]) {
    await page.evaluate((c) => { window.closeCode = c; window.closeDelay = 0; }, code);
    await page.locator(".host[data-id=rdp] .open").tap();
    await page.waitForFunction(() => /세션이 끝났습니다/.test(document.querySelector("#status h2")?.textContent || ""), null, { timeout: 5000 });
    assert(why.test(await text("#status")), `${code}: ${await text("#status")}`);
    const opened = await page.evaluate(() => wsUrls.length);
    await page.waitForTimeout(2600); // the first retry after a drop comes after 2 s
    assert(await page.evaluate(() => wsUrls.length) === opened, `signed in again after ${code}`);
    assert(await page.locator("#status [data-a=retry]").isVisible(), "no way to connect again");
    await page.locator("#status [data-a=list]").tap();
    await page.waitForSelector("#list:not([hidden])");
  }
  // An answer isn't a dropped line: the person at the PC said no (trying again by itself would
  // ask them again and again), or it can't be done as it is. It is said, and the trying stops.
  for (const [code, why, reason] of [[4027, /‘아니요’/, ""], [4028, /다른 서비스/, ""], [4043, /원격 데스크톱 로그인을 허용하지/, ""], [4044, /네트워크 수준 인증/, ""], [4099, /a reason from the gateway/, "a reason from the gateway"]]) {
    await page.evaluate(([c, r]) => { window.closeCode = c; window.closeReason = r; window.closeDelay = 0; }, [code, reason]);
    await page.locator(".host[data-id=rdp] .open").tap();
    await page.waitForSelector("#status [data-a=retry]", { timeout: 5000 });
    await page.waitForFunction((r) => new RegExp(r).test(document.querySelector("#status")?.textContent || ""), why.source, { timeout: 3000 }).catch(async () => assert(false, `${code}: ${await text("#status")}`));
    const opened = await page.evaluate(() => wsUrls.length);
    await page.waitForTimeout(2600);
    assert(await page.evaluate(() => wsUrls.length) === opened, `tried again by itself after ${code}`);
    await page.locator("#status [data-a=list]").tap();
    await page.waitForSelector("#list:not([hidden])");
  }
  // The same no on the way back from a drop.
  await page.evaluate(() => { window.closeCode = 1006; window.closeReason = ""; });
  await page.locator(".host[data-id=rdp] .open").tap();
  await page.waitForFunction(() => /2초 뒤 다시 시도/.test(document.querySelector("#status")?.textContent || ""), null, { timeout: 10000 });
  await page.evaluate(() => { window.closeCode = 4027; });
  await page.waitForFunction(() => /거절/.test(document.querySelector("#status h2")?.textContent || ""), null, { timeout: 10000 });
  await page.locator("#status [data-a=list]").tap();
  await page.waitForSelector("#list:not([hidden])");
  for (const [code, again] of [[1000, true], [4040, false], [4027, false]]) {
    const app = await ctx.newPage();
    await app.addInitScript((c) => {
      window.sent = []; window.ipc = { postMessage: (m) => window.sent.push(JSON.parse(m)) };
      window.closeCode = c; window.closeReason = c === 4040 ? "srv.rdpSignedOut" : "srv.deviceClosed"; window.closeDelay = 1500;
      let Rfb; // (told it connected, as a working session would be: only a drop after that reconnects)
      Object.defineProperty(window, "RFB", { configurable: true, get: () => Rfb, set: (Base) => {
        Rfb = class extends Base { constructor(...a) { super(...a); setTimeout(() => this.dispatchEvent(new Event("connect")), 50); } };
      } });
    }, code);
    await app.goto(`${base}?open=rdp`);
    await app.waitForFunction(() => sent.some((m) => m.ev === "reconnecting" || m.ev === "error"), null, { timeout: 10000 });
    const said = await app.evaluate(() => sent.find((m) => m.ev === "reconnecting" || m.ev === "error"));
    assert(again ? said.ev === "reconnecting" : said.ev === "error" && (code === 4040 ? said.kind === "lost" && /로그아웃/.test(said.msg) : said.kind === "declined"), `app window after ${code}: ${JSON.stringify(said)}`);
    await app.close();
  }

  // Each system gets its own keys and words: a Linux device isn't a Mac.
  const others = st.hosts;
  st.hosts = ["mac", "windows", "linux"].map((os) => ({ id: `keys-${os}`, label: os, host: `${os}.local`, user: "kim", os, kind: "vnc", has_pw: true, account: "" }));
  for (const [id, copy, mods, sent] of [["keys-mac", "⌘ C", "⌘⌥⌃⇧", /⌘V/], ["keys-windows", "Ctrl C", "CtrlAlt⇧⊞", /PC에서 Ctrl\+V/], ["keys-linux", "Ctrl C", "CtrlAlt⇧Super", /기기에서 Ctrl\+V/]]) {
    const dev = await ctx.newPage();
    await dev.addInitScript(() => { window.closeDelay = 60000; });
    await dev.goto(base);
    await dev.locator(`.host[data-id=${id}] .open`).tap();
    await dev.locator("#tools [data-t=keys]").tap({ timeout: 5000 }).catch(async () => assert(false, `${id} didn't open: ${await dev.locator("body").innerText()}`));
    const keys = await dev.locator("#sheet").innerText();
    assert(keys.includes(copy) && (copy.startsWith("⌘") || !/⌘|⌥|Spotlight/.test(keys)), `${id}'s shortcuts: ${keys}`);
    const held = (await dev.locator("#sheet [data-mod]").allInnerTexts()).join("");
    assert(held === mods, `${id}'s keys to hold: ${held}`);
    await dev.locator("#tools [data-t=clip]").tap();
    await dev.fill("#clipOut", "abc");
    await dev.locator("#sheet [data-a=send]").tap();
    await dev.waitForFunction((r) => new RegExp(r).test(document.body.innerText), sent.source, { timeout: 3000 }).catch(() => assert(false, `${id}: where to paste isn't said`));
    await dev.close();
  }
  st.hosts = others;

  st.restricted = true;
  st.hosts = [st.hosts[0]];
  await page.waitForSelector("#list:not([hidden])");
  await page.locator("#logout").tap();
  await page.waitForSelector("#login:not([hidden])");
  await page.evaluate(() => (window.closeCode = 4010));
  await page.fill("#pin", "123456");
  await page.locator("#loginForm button").tap();
  await page.waitForSelector("#list:not([hidden])");
  assert(await page.locator("[data-tab=accounts]").isHidden(), "restricted address book showed accounts");
  assert(await page.locator(".host[data-id]").count() === 1, "unexpected host list");
  assert(await page.locator("#hosts [data-edit], #hosts [data-new]").count() === 0, "restricted address book showed editing controls");
  await page.locator(".host[data-id=mom] .open").tap();
  await page.waitForSelector("#status [data-a=retry]");
  assert(await page.locator("#status [data-a=fix]").count() === 0, "restricted password recovery offered edits");

  assert(!errors.length, `page errors: ${errors.join("; ")}`);
  console.log("PASS: QR transport and Serve states, phone viewer sign-in transport, lockout, expiry, login fix route, toolbar");
} finally {
  try {
    await browser?.close();
  } finally {
    const closed = new Promise((resolve, reject) => server.close(err => err ? reject(err) : resolve()));
    server.closeAllConnections();
    await closed;
  }
}
