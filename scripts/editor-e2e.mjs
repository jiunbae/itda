// The connection editor against the real web/ frontend (no app): accessible type selection and validation,
// group chips, the high-performance block and its events, and Enter while composing Korean.
//   PLAYWRIGHT=/path/to/playwright/index.mjs CHROMIUM=/path/to/chrome node scripts/editor-e2e.mjs
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
const root = path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "web");
const pw = await import(process.env.PLAYWRIGHT ? pathToFileURL(process.env.PLAYWRIGHT).href : "playwright");
const assert = (c, m) => { if (!c) throw new Error(m); };
const assertFieldError = async (field, error, message) => {
  assert(await error.isVisible() && await error.innerText() === message, `missing inline error: ${message}`);
  assert(await field.getAttribute("aria-invalid") === "true", `field is not marked invalid: ${message}`);
  assert(await field.getAttribute("aria-describedby") === await error.getAttribute("id"), `field does not describe its error: ${message}`);
  assert(await error.getAttribute("role") === "alert", `inline error is not a live alert: ${message}`);
  assert(await field.evaluate(el => document.activeElement === el), `invalid field did not receive focus: ${message}`);
};
const assertFieldErrorCleared = async (field, error) => {
  assert(await error.textContent() === "", "inline error remains after correction");
  assert(await field.getAttribute("aria-invalid") === null, "invalid state remains after correction");
  assert(await field.getAttribute("aria-describedby") === null, "error relationship remains after correction");
};
const server = http.createServer((req, res) => {
  const p = new URL(req.url, "http://localhost").pathname;
  try {
    res.setHeader("Content-Type", p.endsWith(".js") ? "text/javascript" : p.endsWith(".css") ? "text/css" : "text/html");
    res.end(fs.readFileSync(path.join(root, p === "/" ? "index.html" : p)));
  } catch { res.writeHead(404); res.end(); }
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
// ENGINE=webkit runs it in WebKit, as the Mac app's WKWebView.
const engine = process.env.ENGINE || "chromium";
const exe = engine === "chromium" ? process.env.CHROMIUM : process.env.WEBKIT;
const browser = await pw[engine].launch(exe ? { executablePath: exe } : {});
try {
  // On Windows the editor has both display and input tabs to skip for files-only devices.
  const windows = await browser.newPage({
    locale: "en-US",
    userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
  });
  const windowsErrors = [];
  windows.on("pageerror", (e) => windowsErrors.push(e.message));
  await windows.addInitScript(() => (window.ipc = { postMessage: (s) => (window.sent ??= []).push(JSON.parse(s)) }));
  await windows.goto(`http://127.0.0.1:${server.address().port}/?lang=en`);
  await windows.evaluate(() => itda.recv({
    type: "state",
    hosts: [],
    settings: { onboarded: false, theme: "light", defaults: {} },
  }));
  await windows.getByRole("button", { name: /^Files only \(NAS\/server\)/ }).click();
  const windowsEditor = windows.locator('[data-key="edit"]');
  assert(await windowsEditor.locator('[data-kind="files"]').getAttribute("class") === "on", "onboarding did not select files only");
  assert(await windowsEditor.getByLabel("SSH password", { exact: true }).isVisible(), "onboarding did not open the SSH login editor");
  const tablist = windowsEditor.getByRole("tablist");
  assert(await tablist.getByRole("tab").count() === 2, "files-only editor exposes a display or input tab");
  assert(await windowsEditor.locator('[data-tab="display"]').isHidden(), "Windows display tab is visible for files only");
  assert(await windowsEditor.locator('[data-tab="input"]').isHidden(), "Windows input tab is visible for files only");
  const generalTab = tablist.locator('[data-tab="general"]');
  const connectionTab = tablist.locator('[data-tab="conn"]');
  await windows.waitForTimeout(150); // Let the editor's initial-focus timer finish.
  await generalTab.focus();
  for (const [key, tab] of [
    ["ArrowRight", connectionTab], ["ArrowRight", generalTab],
    ["ArrowLeft", connectionTab], ["Home", generalTab], ["End", connectionTab],
  ]) {
    await windows.keyboard.press(key);
    assert(await tab.getAttribute("aria-selected") === "true", `${key} selected the wrong files-only tab`);
    assert(await tab.evaluate(el => document.activeElement === el), `${key} did not focus the selected files-only tab`);
  }
  await windows.keyboard.press("Home");

  const addressCases = [
    ["host:0", false], ["host:70000", false], ["host:", false], ["host:abc", false],
    ["[::1]:0", false], ["[::1]:65536", false], ["[::1]:", false], ["[::1]:bad", false],
    ["2001:db8:1::0", true], ["fe80::", true], ["::1", true], ["2001:db8::1", true],
    ["[::1]", true], ["[::1]:65535", true], ["host:1", true], ["192.0.2.5:2222", true],
  ];
  const windowsSaved = () => windows.evaluate(() => (window.sent || []).filter(x => x.cmd === "save_host"));
  const address = windowsEditor.getByRole("textbox", { name: "Address", exact: true });
  const addressError = windowsEditor.locator("#e-host");
  await connectionTab.click();
  await windowsEditor.locator('[data-x="save"]').click();
  await assertFieldError(address, addressError, "Enter an address");
  await address.fill("invalid address");
  await windowsEditor.locator('[data-x="save"]').click();
  await assertFieldError(address, addressError, "An address can’t contain spaces");
  assert((await windowsSaved()).length === 0, "invalid address was saved");
  await address.fill("nas.local");
  await assertFieldErrorCleared(address, addressError);
  for (const [value, valid] of addressCases) {
    const before = (await windowsSaved()).length;
    await address.fill(value);
    await windowsEditor.locator('[data-x="save"]').click();
    const saves = await windowsSaved();
    assert(saves.length === before + Number(valid), `unexpected validation result for ${value}`);
    if (!valid) {
      await assertFieldError(address, addressError, "The port number isn’t valid");
      continue;
    }
    const { host, request } = saves.at(-1);
    assert(host.host === value && host.kind === "files" && host.os === "linux", `changed submitted file profile for ${value}`);
    await windows.evaluate(request => {
      itda.recv({ type: "saved", id: "nas", request });
      openEdit({ kind: "files", os: "linux" });
    }, request);
  }
  await windows.evaluate(() => {
    closeModal();
    go('nearby');
    itda.recv({ type: 'found', found: [], scan_status: 'permission_denied' });
  });
  await windows.getByRole('status').filter({ hasText: 'Windows denied network access' }).waitFor();
  assert(await windows.locator('[data-act="sys-local-network"]').count() === 0, 'Windows showed the Mac-only system settings action');
  assert(!windowsErrors.length, `Windows fixture errors: ${windowsErrors}`);
  await windows.close();

  const page = await browser.newPage({locale:'ko-KR', userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/537.36" });
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.addInitScript(() => (window.ipc = { postMessage: (s) => (window.sent ??= []).push(JSON.parse(s)) }));
  await page.goto(`http://127.0.0.1:${server.address().port}`);
  const mac = { id: "mac", name: "Mac", host: "mac.local", user: "a", os: "mac", group: "Home", groups: ["Home"], opts: {}, hp: { on: false, port: 0 }, ssh: { on: false, user: "", port: 0 } };
  const pc = { id: "pc", name: "PC", host: "pc.local", user: "a", os: "windows", group: "", groups: [], opts: {}, hp: { on: false, port: 0 }, ssh: { on: false, user: "", port: 0 } };
  const saved = () => page.evaluate(() => (window.sent || []).filter((x) => x.cmd === "save_host"));
  await page.evaluate(([a, b]) => { itda.recv({ type: "state", hosts: [a, b], settings: { onboarded: true, theme: "light", defaults: {} } }); }, [mac, pc]);
  await page.getByRole('button', { name: '공유', exact: true }).click();
  const shareAddresses = page.locator('.share-page .urls code');
  assert(await shareAddresses.count() === 0, 'Share displayed an address before receiving the Mac hostname');
  const reportShare = local_name => page.evaluate(local_name => itda.recv({
    type: 'share', builtin: true, local_name, user: 'alex', tailscale: 'studio.example.ts.net',
  }), local_name);
  await reportShare('');
  const hostnameHint = page.locator('.share-page').getByText(/로컬 호스트 이름/);
  assert(await hostnameHint.isVisible(), 'missing Mac hostname has no recovery instructions');
  assert(await shareAddresses.count() === 1 && await shareAddresses.first().innerText() === 'studio.example.ts.net', 'missing LAN hostname hid or replaced the reported Tailscale address');
  await page.getByRole('button', { name: '공유 설정 열기' }).click();
  assert(await page.evaluate(() => sent.at(-1)?.url === 'x-apple.systempreferences:com.apple.Sharing-Settings.extension'), 'hostname recovery did not request Sharing settings');
  await reportShare('studio.local');
  assert(await shareAddresses.count() === 2 && await shareAddresses.first().innerText() === 'studio.local', 'reported LAN hostname did not appear');
  assert(await hostnameHint.count() === 0, 'hostname recovery hint remained after the hostname arrived');
  await page.getByRole('button', { name: '모든 연결', exact: true }).click();
  console.log('PASS: Share uses the reported Mac hostname and provides recovery when unavailable');
  await page.setViewportSize({ width: 720, height: 450 });
  assert(await page.getByRole('button', { name: '파일 브라우저', exact: true }).count() === 1, 'collapsed navigation lost its name');
  assert(await page.getByRole('button', { name: '설정', exact: true }).count() === 1, 'collapsed settings lost its name');
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.evaluate(h => openEdit(h), mac);
  // Chips: Enter and comma add, existing spelling wins, × removes.
  // openModal focuses the first field 30 ms later; let that happen before typing elsewhere.
  // (The browser's own autofocus comes first, openModal's timer after it: wait out both.)
  const settled = async () => {
    await page.waitForFunction(() => document.activeElement && document.activeElement.closest(".dialog"));
    await page.waitForTimeout(150);
  };
  // A saved device opens at its title and tabs, also where the dialog has to scroll.
  await page.setViewportSize({ width: 1024, height: 640 });
  for (const [h, remoteDesktop] of [[mac, false], [{ kind: 'rdp', os: 'windows', name: 'RDP' }, true]]) {
    await page.evaluate(h => openEdit(h), h);
    await settled();
    const body = page.locator('[data-key="edit"] .body');
    if (h.id) {
      assert(await body.evaluate(b => b.scrollHeight > b.clientHeight), 'fixture: the editor fits without scrolling');
      assert(await body.evaluate(b => b.scrollTop) === 0, `${h.name}: the editor opened with its title and tabs scrolled away`);
    }
    await page.locator('[data-tab=display]').click();
    assert(await page.locator('.rdp-resize').isVisible() === remoteDesktop, `${h.name}: Remote Desktop option shown: ${!remoteDesktop}`);
    await page.evaluate(() => closeModal('edit'));
  }
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.evaluate(h => openEdit(h), mac);
  await settled();
  // A keyboard-only user must stay in the modal, including reverse traversal and
  // nested confirmations; closing restores the actual trigger rather than <body>.
  assert(await page.getByRole('dialog', { name: '연결 편집' }).count() === 1, 'editor has no named dialog');
  const namedEditor = page.getByRole('dialog', { name: '연결 편집' });
  const typeGroup = editor => editor.getByRole('radiogroup', { name: '종류', exact: true });
  const assertType = async (types, name) => {
    assert(await types.getByRole('radio', { checked: true }).count() === 1, `expected one checked type for ${name}`);
    assert(await types.getByRole('radio', { checked: false }).count() === 4, `expected four unchecked types for ${name}`);
    assert(await types.getByRole('radio', { name, exact: true, checked: true }).count() === 1, `${name} is not checked`);
  };
  await assertType(typeGroup(namedEditor), 'Mac');
  for (const name of ['이름', '주소', 'Mac 계정 이름']) {
    assert(await namedEditor.getByRole('textbox', { name, exact: true }).isVisible(), `missing textbox label: ${name}`);
  }
  assert(await namedEditor.getByLabel('Mac 로그인 암호', { exact: true }).isVisible(), 'password field is unnamed');
  assert(await namedEditor.getByRole('combobox', { name: '로그인', exact: true }).isVisible(), 'account selector is unnamed');
  for (let i = 0; i < 50; i++) {
    await page.keyboard.press(i < 25 ? 'Tab' : 'Shift+Tab');
    assert(await page.evaluate(() => !!document.activeElement.closest('#modals [data-key="edit"]')), 'Tab escaped the editor');
  }
  await page.locator('[data-tab=general]').focus();
  await page.keyboard.press('ArrowRight');
  assert(await page.locator('[data-tab=display]').getAttribute('aria-selected') === 'true', 'arrow key did not select display tab');
  assert(await namedEditor.getByRole('combobox', { name: '다중 모니터 표시', exact: true }).isVisible(), 'monitor selector is unnamed');
  await page.keyboard.press('Home');
  assert(await page.locator('[data-tab=general]').getAttribute('aria-selected') === 'true', 'Home did not select first tab');
  await page.locator('#f-host').focus();
  await page.evaluate(() => confirmDialog('검토 확인', '테스트', '확인', false, () => {}));
  await settled();
  assert(await page.locator('[data-key=edit]').evaluate(e => e.inert), 'underlying modal is not inert');
  await page.keyboard.press('Escape');
  assert(await page.locator('#f-host').evaluate(e => document.activeElement === e), 'nested modal did not return focus');
  await page.evaluate(() => closeModal());
  await page.locator('#newBtn').focus();
  await page.keyboard.press('Enter');
  await settled();
  const newEditor = page.getByRole('dialog', { name: '새 연결', exact: true });
  const newTypes = typeGroup(newEditor);
  await assertType(newTypes, 'Mac');
  await newEditor.locator('[data-tab=general]').focus();
  await page.keyboard.press('Tab');
  const macType = newTypes.getByRole('radio', { name: 'Mac', exact: true });
  assert(await macType.evaluate(radio => document.activeElement === radio), 'Tab did not enter the Type group on its selected option');
  await page.keyboard.press('ArrowRight');
  await assertType(newTypes, 'Windows 원격 데스크톱');
  await page.keyboard.press('ArrowDown');
  await assertType(newTypes, 'Windows · Itda');
  await page.keyboard.press('ArrowRight');
  await assertType(newTypes, 'Linux · 기타 VNC');
  await newEditor.locator('[data-tab=conn]').click();
  assert(await newEditor.getByRole('checkbox', { name: 'SSH로 암호화해서 연결' }).isVisible(), 'Linux SSH toggle is hidden');
  await newEditor.locator('[data-tab=general]').click();
  const linuxType = newTypes.getByRole('radio', { checked: true });
  await linuxType.focus();
  await page.keyboard.press('ArrowRight');
  await assertType(newTypes, '파일만 (SSH)');
  await page.keyboard.press('ArrowDown');
  await assertType(newTypes, 'Mac');
  await page.keyboard.press('ArrowUp');
  const filesType = newTypes.getByRole('radio', { checked: true });
  assert(await filesType.evaluate(radio => radio.dataset.kind === 'files' && document.activeElement === radio), 'arrow did not wrap to and focus Files only');
  await page.keyboard.press('Space');
  await assertType(newTypes, '파일만 (SSH)');
  await page.keyboard.press('Tab');
  assert(await newEditor.locator('#f-name').evaluate(input => document.activeElement === input), 'Tab did not leave the Type group');
  assert(await newEditor.getByLabel('SSH 암호', { exact: true }).isVisible(), 'files-only SSH password is hidden');
  await newEditor.locator('[data-tab=conn]').click();
  assert(await newEditor.getByLabel('SSH로 암호화해서 연결', { exact: true }).isHidden(), 'files-only SSH tunnel toggle is visible');
  assert((await saved()).length === 0, 'keyboard activation of a type saved the dialog');
  await page.keyboard.press('Escape');
  assert(await page.locator('#newBtn').evaluate(e => document.activeElement === e), 'editor did not restore trigger focus');
  await page.evaluate(h => openEdit(h), mac);
  await settled();
  const chips = () => page.locator("#group-chips [data-chip]").evaluateAll((e) => e.map((x) => x.dataset.chip));
  await page.locator("#f-group").fill("회사");
  await page.locator("#f-group").press("Enter");
  await page.locator("#f-group").pressSequentially("home,여행,");
  assert(JSON.stringify(await chips()) === JSON.stringify(["Home", "회사", "여행"]), `chips ${await chips()}`);
  await page.locator('[data-chip-x="회사"]').click();
  assert((await saved()).length === 0, "Enter in the group field saved the dialog");
  // Enter finishing Korean composition: neither a chip nor a save.
  await page.locator("#f-group").fill("집");
  await page.locator("#f-group").evaluate((e) => e.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", isComposing: true, bubbles: true, cancelable: true })));
  assert((await saved()).length === 0, "composing Enter saved the dialog");
  // HP turned on from the editor, then saved: the setup stays on.
  await page.locator("[data-tab=conn]").click();
  assert(await namedEditor.getByRole('textbox', { name: '같은 네트워크 주소 (선택)', exact: true }).isVisible(), 'LAN address is unnamed');
  assert(await namedEditor.getByRole('checkbox', { name: '클립보드 공유', exact: true }).isVisible(), 'clipboard option is unnamed');
  const sshToggle = namedEditor.getByRole('checkbox', { name: 'SSH로 암호화해서 연결', exact: true });
  await sshToggle.check();
  assert(await namedEditor.getByLabel('SSH 사용자', { exact: true }).isVisible(), 'SSH user field is unnamed');
  const sshPort = namedEditor.getByLabel('SSH 포트', { exact: true });
  const sshPortError = namedEditor.locator('#e-ssh');
  assert(await sshPort.isVisible(), 'SSH port field is unnamed');
  await sshPort.fill('65536');
  await namedEditor.locator('[data-tab=general]').click();
  await namedEditor.locator('[data-x=save]').click();
  await assertFieldError(sshPort, sshPortError, '1–65535 사이의 숫자');
  await sshPort.press('Enter');
  await assertFieldError(sshPort, sshPortError, '1–65535 사이의 숫자');
  assert((await saved()).length === 0, 'invalid SSH port was saved');
  await sshPort.fill('2222');
  await assertFieldErrorCleared(sshPort, sshPortError);
  await sshPort.fill('abc');
  await sshPort.press('Enter');
  await assertFieldError(sshPort, sshPortError, '1–65535 사이의 숫자');
  await sshToggle.uncheck();
  await assertFieldErrorCleared(sshPort, sshPortError);
  await page.locator("#hp-enable").click();
  assert((await page.evaluate(() => sent.at(-1))).cmd === "hp_upgrade", "켜기 did not ask for the upgrade");
  assert(await page.locator('[data-key=edit] .hp-setup').count() === 1, 'HP guide is outside editor keyboard scope');
  await page.locator('[data-hp-action=later]').focus();
  await page.keyboard.press('Tab');
  assert(await page.evaluate(() => !!document.activeElement.closest('[data-key=edit]')), 'Tab escaped via HP guide');

  await page.evaluate(([h, other]) => {
    itda.recv({ type: "hosts", hosts: [{ ...h, hp: { on: true, port: 5910 } }, other] });
    itda.recv({ type: "hp", id: h.id, ready: true, screen: true, access: true });
  }, [mac, pc]);
  await page.locator("#f-lan").fill(" 192.168.32.32 ");
  await page.locator("[data-x=save]").click();
  const s1 = (await saved()).at(-1).host;
  assert(s1.lan === "192.168.32.32", `LAN address not saved: ${s1.lan}`);
  assert(s1.hp.on === true && s1.hp.port === 5910, `save reverted hp: ${JSON.stringify(s1.hp)}`);
  assert(JSON.stringify(s1.groups) === JSON.stringify(["Home", "여행", "집"]) && s1.group === "Home, 여행, 집", `groups ${JSON.stringify(s1.groups)} ${s1.group}`);
  const edit = page.locator('[data-key=edit]');
  const first = (await saved()).at(-1);
  assert(await edit.isVisible() && await edit.locator('[data-x=save]').isDisabled(), 'editor closed before save acknowledgment');
  await page.evaluate(request => itda.recv({ type: 'save_failed', request, error: 'Fixture write failed' }), first.request);
  assert(await edit.locator('[data-save-error]').innerText() === 'Fixture write failed', 'write failure was not shown');
  assert(await edit.locator('#f-lan').inputValue() === ' 192.168.32.32 ', 'write failure erased the input');
  await edit.locator('[data-x=save]').click();
  const retry = (await saved()).at(-1);
  assert(retry.request !== first.request, 'retry shares the previous save request');
  await page.evaluate(request => itda.recv({ type: 'saved', request, id: 'mac' }), first.request);
  assert(await edit.isVisible(), 'stale success closed the editor');
  await page.evaluate(request => itda.recv({ type: 'saved', request, id: 'mac' }), retry.request);
  assert(await edit.count() === 0, 'matching success did not close the editor');

  // Another connection's HP result leaves this editor alone.
  await page.evaluate((h) => openEdit(h), pc);
  await settled();
  const savedTypes = typeGroup(namedEditor);
  await assertType(savedTypes, 'Windows · Itda');
  await page.locator("[data-tab=conn]").click();
  assert(await page.locator(".hp-box").isHidden(), "HP block shown for a Windows connection");
  await page.evaluate(() => itda.recv({ type: "hp", id: "mac", ready: true, screen: true, access: true }));
  assert(await page.locator(".hp-box").isHidden(), "another connection's HP event changed this editor");
  // Switching the kind to Mac shows it.
  await page.locator("[data-tab=general]").click();
  await savedTypes.getByRole('radio', { name: 'Mac', exact: true }).click();
  await assertType(savedTypes, 'Mac');
  await page.locator("[data-tab=conn]").click();
  assert(await page.locator(".hp-box").isVisible(), "HP block missing after switching to Mac");
  // A late remote-guide failure remains visible after the guide panel closes.
  await page.evaluate(() => {
    ItdaHpSetup.close();
    itda.recv({ type: "hp", id: "mac", helper: true, error: "원격 Mac에 Itda가 설치되어 있지 않습니다" });
  });
  assert(await page.getByText("Mac 권한 도우미를 열지 못했습니다 — 원격 Mac에 Itda가 설치되어 있지 않습니다", { exact: true }).isVisible(), "closed-guide error was swallowed");
  // Group suggestions (drawn by the page: WKWebView shows no <datalist>): other connections'
  // groups, filtered as you type, picked with the arrows and Enter or a click.
  await page.evaluate(() => closeModal());
  const work = { ...pc, id: "work", name: "Work", host: "work.local", group: "회사, 집", groups: ["회사", "집"] };
  await page.evaluate(([a, b, c]) => { itda.recv({ type: "hosts", hosts: [a, b, c] }); openEdit(b); }, [mac, pc, work]);
  await page.waitForTimeout(150); // (openModal's own focus timer first)
  await page.locator("#f-group").focus();
  const sugs = () => page.locator("#group-suggest [data-sug]").evaluateAll((e) => e.map((x) => x.dataset.sug));
  assert(await page.locator("#group-suggest").isVisible(), "no suggestions on focus");
  assert(JSON.stringify((await sugs()).sort()) === JSON.stringify(["Home", "집", "회사"].sort()), `suggestions ${await sugs()}`);
  await page.locator("#f-group").pressSequentially("ho");
  assert(JSON.stringify(await sugs()) === JSON.stringify(["Home"]), `filtered ${await sugs()}`);
  await page.locator("#f-group").press("Enter");
  assert(JSON.stringify(await chips()) === JSON.stringify(["Home"]), `Enter did not take the suggestion: ${await chips()}`);
  assert(!(await sugs()).includes("Home"), "a group already on the connection is still suggested");
  await page.locator("#f-group").press("ArrowDown"); // with nothing typed: first suggestion
  await page.locator("#f-group").press("Enter");
  assert((await chips()).length === 2, `arrow + Enter: ${await chips()}`);
  // The active choice is exposed to assistive tech.
  await page.locator("#f-group").press("Backspace"); // removes the last chip: suggested again
  assert(JSON.stringify((await sugs()).sort()) === JSON.stringify(["집", "회사"].sort()), `Backspace did not refresh suggestions: ${await sugs()}`);
  await page.locator("#f-group").press("ArrowDown");
  const aria = () => page.evaluate(() => { const g = document.querySelector("#f-group"); const a = g.getAttribute("aria-activedescendant"); return { expanded: g.getAttribute("aria-expanded"), active: a, selected: a && document.getElementById(a)?.getAttribute("aria-selected") }; });
  let a = await aria();
  assert(a.expanded === "true" && a.active === "group-sug-0" && a.selected === "true", `ARIA ${JSON.stringify(a)}`);
  // Keys while composing (Korean IME) are the IME's: no highlight move, and Escape neither
  // closes the list nor the dialog.
  const composing = (key) => page.locator("#f-group").evaluate((g, key) => { const e = new KeyboardEvent("keydown", { key, isComposing: true, bubbles: true, cancelable: true }); g.dispatchEvent(e); return e.defaultPrevented; }, key);
  assert(!(await composing("ArrowDown")) && !(await composing("ArrowUp")), "composing arrows taken by the list");
  assert((await aria()).active === "group-sug-0", "composing arrow moved the highlight");
  await composing("Escape");
  assert(await page.locator("#group-suggest").isVisible() && await page.locator("#modals .scrim").count() === 1, "composing Escape closed something");
  // Escape closes the list (and says so); typing brings it back.
  await page.locator("#f-group").press("Escape");
  a = await aria();
  assert(await page.locator("#group-suggest").isHidden() && a.expanded === "false" && !a.active, `Escape ${JSON.stringify(a)}`);
  assert(await page.locator("#modals .scrim").count() === 1, "Escape in the list closed the dialog");
  // A real click on a choice picks it and leaves the focus in the field.
  await page.locator("#f-group").pressSequentially("집");
  await page.locator('#group-suggest [data-sug="집"]').click();
  assert(JSON.stringify(await chips()) === JSON.stringify(["Home", "집"]), `click: ${await chips()}`);
  assert(await page.evaluate(() => document.activeElement.id) === "f-group", "click took the focus");
  await page.locator('#group-suggest [data-sug="회사"]').click();
  assert(await page.locator("#group-suggest").isHidden(), "suggestions left with nothing to suggest");
  // A new group still goes in as typed, and Enter didn't save the dialog on the way.
  await page.locator("#f-group").fill("여행");
  await page.locator("#f-group").press("Enter");
  assert((await chips()).includes("여행"), "new group not added");
  assert((await saved()).filter((x) => x.host.id === "work").length === 0, "Enter in the group field saved");
  await page.evaluate(() => closeModal());
  // OS marks: a card with a preview keeps a small OS badge; without one the big mark shows.
  await page.evaluate(([a, b]) => itda.recv({ type: "hosts", hosts: [a, { ...b, thumb: 1 }] }), [mac, pc]);
  assert(await page.locator('.card[data-id="pc"] .os-badge[title="Windows"]').count() === 1, "no OS badge on a card with a preview");
  assert(await page.locator('.card[data-id="mac"] .os-badge').count() === 0, "badge on a card without a preview");
  assert(await page.locator('.card[data-id="mac"] .ph .osm-mac').count() === 1, "big Mac mark missing");
  // A files-only device (a headless server): its card opens files, never a screen session.
  const nas = { id: "nas", name: "NAS", host: "nas.local:2222", user: "pi", kind: "files", os: "linux", group: "", groups: [], opts: {}, hp: { on: false, port: 0 }, ssh: { on: false, user: "", port: 0 } };
  await page.evaluate(([a, b, c]) => { itda.recv({ type: "hosts", hosts: [a, b, c] }); window.launched = []; window.ItdaFiles.launch = (h) => window.launched.push(h.id); }, [mac, pc, nas]);
  const nasCard = page.locator('.card[data-id="nas"]');
  assert((await nasCard.locator('[data-act="connect"]').innerText()).includes("파일 열기"), "files-only card does not say it opens files");
  const before = (await page.evaluate(() => sent.filter((x) => x.cmd === "connect").length));
  await nasCard.locator('[data-act="connect"]').click();
  await nasCard.dblclick();
  assert(JSON.stringify(await page.evaluate(() => launched)) === '["nas","nas"]', `files-only open: ${await page.evaluate(() => JSON.stringify(launched))}`);
  assert((await page.evaluate(() => sent.filter((x) => x.cmd === "connect").length)) === before, "files-only device asked for a screen session");
  // The app saying so (after "save and open") opens the files too.
  await page.evaluate(() => itda.recv({ type: "open_files", id: "nas" }));
  assert((await page.evaluate(() => launched.length)) === 3, "open_files did not open the files");
  // Its editor: SSH words, no display/keyboard settings, saving opens files.
  await page.evaluate((h) => openEdit(h), nas);
  await settled();
  assert(await page.locator('.kind-seg [data-kind="files"]').getAttribute("class") === "on", "files kind not selected");
  assert(await page.locator("[data-tab=display]").isHidden(), "display tab shown for a files-only device");
  assert((await page.locator("#pass-label").innerText()) === "SSH 암호", "password is not the SSH one");
  assert((await page.locator('[data-key=edit] [data-x="connect"]').innerText()).includes("파일 열기"), "save button does not open files");
  await page.locator("[data-tab=conn]").click();
  assert(await page.locator('[data-opt="clipboard"]').evaluate((e) => e.closest(".opt").hidden), "screen options shown for a files-only device");
  await page.locator("[data-tab=general]").click();
  await page.locator('.kind-seg [data-kind="linux"]').click();
  assert(await page.locator("[data-tab=display]").isVisible() && (await page.locator("#pass-label").innerText()) !== "SSH 암호", "switching back kept the files-only layout");
  await page.locator('.kind-seg [data-kind="files"]').click();
  await page.locator("[data-x=save]").click();
  const s3 = (await saved()).at(-1).host;
  assert(s3.kind === "files" && s3.os === "linux" && s3.user === "pi" && s3.ssh.on === false, `files-only save: ${JSON.stringify({ kind: s3.kind, os: s3.os, user: s3.user, ssh: s3.ssh })}`);
  await page.evaluate(() => closeModal());
  // A NAS found on this Wi-Fi only through SSH (Bonjour _sftp-ssh/_ssh) is offered as a
  // files-only device on its advertised port; a saved one (the "NAS" above, pi) isn't offered again.
  const nasFound = { name: "Backup NAS", host: "backup.local:2222", hostname: "backup.local", ip: "192.168.0.70", port: 0, os: "", itda: false, share: false, rdp: false, ssh_port: 2222, files_only: true };
  const savedPi = { name: "pi", host: "pi.local", hostname: "pi.local", ip: "192.168.0.71", port: 0, os: "", itda: false, share: false, rdp: false, ssh_port: 22, files_only: true };
  await page.evaluate(([a, b]) => { S.hosts.push({ id: "pi", name: "pi", host: "pi.local", user: "pi", kind: "files", os: "linux", group: "", groups: [], opts: {}, hp: { on: false, port: 0 }, ssh: { on: false, user: "", port: 0 } }); itda.recv({ type: "found", found: [a, b], scan_status: "finished" }); go("nearby"); }, [nasFound, savedPi]);
  const nasRow = page.locator('.found', { has: page.locator('[data-act="add-found"][data-host="backup.local:2222"]') });
  assert(await nasRow.count() === 1 && (await nasRow.innerText()).includes("파일만 (SSH)") && (await nasRow.innerText()).includes("SSH 2222"), "SSH-only NAS not offered as files-only with its port");
  assert(await page.locator('[data-act="add-found"][data-host="pi.local"]').count() === 0, "a saved SSH device was offered again");
  const savedNasFound = { ...nasFound, name: "NAS again", host: "nas.local:2222", hostname: "nas.local", ip: "192.168.0.69" };
  assert(await page.evaluate(() => sent.at(-1)?.cmd === 'scan'), 'Entering Nearby with cached devices did not refresh discovery');
  await page.evaluate(([a, b, c]) => itda.recv({ type: "found", found: [a, b, c], scan_status: "finished" }), [nasFound, savedPi, savedNasFound]);
  assert(await page.locator('[data-act="add-found"][data-host="nas.local:2222"]').count() === 0, "the saved files-only NAS was offered again");
  // That files-only entry doesn't hide the same machine's screen turned on later.
  const piScreen = { name: "pi screen", host: "pi.local", hostname: "pi.local", ip: "192.168.0.71", port: 5900, os: "", itda: false, share: true, rdp: false, ssh_port: 0, files_only: false };
  await page.evaluate(([a, b, c]) => itda.recv({ type: "found", found: [a, b, c], scan_status: "finished" }), [nasFound, savedPi, piScreen]);
  assert(await page.locator('[data-act="add-found"][data-host="pi.local"]').count() === 1, "a saved files-only entry hid the same address's screen");
  await page.evaluate(([a, b, c]) => itda.recv({ type: "found", found: [a, b, c], scan_status: "finished" }), [nasFound, savedPi, savedNasFound]);
  await nasRow.locator('[data-act="add-found"]').click();
  await settled();
  assert(await page.locator('.kind-seg [data-kind="files"]').getAttribute("class") === "on", "SSH-only NAS not added as files-only");
  assert(await page.locator("#f-host").inputValue() === "backup.local:2222", `port not prefilled: ${await page.locator("#f-host").inputValue()}`);
  await page.evaluate(() => { closeModal(); S.hosts = S.hosts.filter(h => h.id !== "pi"); itda.recv({ type: "found", found: [], scan_status: "finished" }); });
  // Choosing how to open a Windows PC says what each way does with several monitors, and a
  // Remote Desktop card says it opens one screen.
  await page.evaluate(() => openEdit({ os: "windows", kind: "rdp", host: "office.local" }));
  await settled();
  assert((await page.locator("#kind-hint").innerText()).includes("가상 화면 하나"), `RDP kind hint: ${await page.locator("#kind-hint").innerText()}`);
  // On a Mac, a Remote Desktop can get this Mac's Itda folder as a drive (off unless chosen);
  // other kinds don't offer it.
  await page.locator('[data-tab="conn"]').click();
  const driveRow = page.locator('.rdp-drive');
  assert(await driveRow.isVisible() && (await driveRow.innerText()).includes("Itda 폴더 공유"), "RDP on a Mac doesn't offer the Itda folder");
  assert(!(await page.locator('[data-opt="drive"]').isChecked()), "the Itda folder is shared by default");
  await page.locator('[data-tab="general"]').click();
  await page.locator('.kind-seg [data-kind="windows"]').click();
  assert(await driveRow.isHidden(), "Itda sharing offers the RDP drive");
  assert((await page.locator("#kind-hint").innerText()).includes("모니터마다"), "Itda sharing hint lacks the monitors note");
  await page.evaluate(() => closeModal());
  await page.evaluate((h) => { itda.recv({ type: "hosts", hosts: [...S.hosts, h] }); go("all"); }, { id: "office", name: "Office", host: "office.local", user: "a", kind: "rdp", os: "windows", group: "", groups: [], opts: {}, hp: { on: false, port: 0 }, ssh: { on: false, user: "", port: 0 } });
  assert((await page.locator('.card[data-id="office"]').innerText()).includes("화면 1개"), "RDP card doesn't say it opens one screen");
  await page.evaluate(() => itda.recv({ type: "hosts", hosts: S.hosts.filter((h) => h.id !== "office") }));
  // Helping a Mac away from home: this computer's next Tailscale step for each state, the
  // other side's steps to send, and the other Mac offered once it shows up.
  const awayStep = () => page.locator('[data-away-step="here"]');
  const openAway = async (tailnet) => {
    await page.evaluate((t) => { S.tailnet = t; closeModal('away-guide'); go("nearby"); }, tailnet);
    await page.locator('[data-act="away-guide"]').click();
    await awayStep().waitFor();
  };
  for (const [tailnet, state, words] of [
    [null, "missing", "Tailscale이 없습니다"],
    [{ installed: true, running: false, state: "NeedsLogin", me: { name: "" }, peers: [] }, "login", "로그인되어 있지 않습니다"],
    [{ installed: true, running: false, state: "NeedsMachineAuth", me: { name: "" }, peers: [] }, "approval", "관리자 승인"],
    [{ installed: true, running: false, state: "Starting", me: { name: "" }, peers: [] }, "starting", "연결하는 중"],
    [{ installed: true, running: false, state: "NoState", me: { name: "" }, peers: [] }, "checking", "확인하고 있습니다"],
    [{ installed: true, running: false, state: "Stopped", me: { name: "" }, peers: [] }, "off", "꺼져 있습니다"],
    [{ installed: true, running: true, state: "Running", me: { name: "helper-mac", dns: "helper-mac.tail.ts.net" }, peers: [] }, "running", "‘helper-mac’"],
  ]) {
    await openAway(tailnet);
    assert(await awayStep().getAttribute("data-state") === state && (await awayStep().innerText()).includes(words), `away guide for ${state}: ${await awayStep().innerText()}`);
    if (state === "missing") assert(await awayStep().locator("a[data-ext]").count() === 1, "no download link when Tailscale is missing");
    if (state !== "running") assert((await page.locator('[data-away-step="add"]').innerText()).includes("켜지면"), `add step before Tailscale is on (${state})`);
  }
  const guideText = await page.locator(".mac-setup-guide").inputValue();
  assert(/Tailscale을 설치/.test(guideText) && /본인 계정으로 로그인/.test(guideText) && /초대 링크로 제 Tailscale 네트워크/.test(guideText)
    && /이 Mac을 선택해 ‘공유’로 제 이메일에 공유/.test(guideText) && /화면 공유를 켜/.test(guideText), `helper guide lacks a step: ${guideText}`);
  assert(!/공유 초대를 보냈다면/.test(guideText), "the guide still tells the other side to accept the helper's share");
  const waitingText = await page.locator('[data-away-step="add"]').innerText();
  assert(waitingText.includes("아직 보이지 않습니다") && waitingText.includes("화면 공유가 켜져"), `waiting step: ${waitingText}`);
  // The other Mac signs in: the open guide offers it, and adding opens its editor.
  await page.evaluate(() => itda.recv({ type: "tailnet", tailnet: { installed: true, running: true, state: "Running", me: { name: "helper-mac" },
    peers: [{ name: "mom-mac", dns: "mom-mac.tail.ts.net", ip: "100.64.0.20", os: "macOS", online: true }] } }));
  const momAdd = page.locator('#modals [data-key="away-guide"] [data-act="add-found"][data-host="mom-mac.tail.ts.net"]');
  await momAdd.waitFor();
  await momAdd.click();
  await settled();
  assert(await page.locator("#f-host").inputValue() === "mom-mac.tail.ts.net" && await page.locator('#modals [data-key="away-guide"]').count() === 0, "adding the other Mac from the guide");
  await page.evaluate(() => closeModal());
  // A tailnet Linux peer answering only SSH is offered as a files-only device.
  await page.evaluate(() => { S.tailnet = { running: true, me: { name: "me", dns: "me.tail.ts.net", ip: "100.64.0.1", os: "macOS", online: true }, peers: [{ name: "backup-box", dns: "backup-box.tail.ts.net", ip: "100.64.0.9", os: "linux", online: true, files_only: true, ssh_port: 2222 }, { name: "manual-box", ip: "fd7a::12", os: "linux", online: true, files_only: true }] }; go("nearby"); });
  await page.locator('[data-act="add-tailnet-files"][data-host="backup-box.tail.ts.net"]').click();
  await settled();
  assert(await page.locator('.kind-seg [data-kind="files"]').getAttribute("class") === "on", "SSH-only peer not added as files-only");
  assert(await page.locator('#f-host').inputValue() === 'backup-box.tail.ts.net:2222', 'Tailnet port was lost');
  await page.evaluate(() => closeModal());
  await page.locator('[data-act="add-tailnet-files"][data-host="fd7a::12"]').click();
  const portPrompt = page.locator('[data-key="tailnet-ssh-port"]');
  await portPrompt.getByRole('spinbutton').fill('65536');
  await portPrompt.locator('form .primary').click();
  assert(await portPrompt.isVisible(), 'Out-of-range SSH port was accepted');
  await portPrompt.getByRole('spinbutton').fill('2023');
  await portPrompt.getByRole('spinbutton').press('Enter');
  assert(await page.locator('#f-host').inputValue() === '[fd7a::12]:2023', 'Manual IPv6 and port were not kept');
  await page.evaluate(() => { closeModal(); go("all"); });
  // A new empty result still updates the page when only the diagnosis changes.
  await page.evaluate(() => {
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText: async text => { window.copiedGuide = text; } },
    });
    go('nearby');
  });
  const diagnosis = page.locator('.nearby-diagnosis [role="status"]');
  const nearbyAction = name => page.locator(`#content [data-act="${name}"]`);
  await diagnosis.filter({ hasText: '찾는 중' }).waitFor();
  const found = (scan_status, devices = []) => page.evaluate(([scan_status, found]) => {
    itda.recv({ type: 'found', found, scan_status });
  }, [scan_status, devices]);

  await found('permission_denied');
  await diagnosis.filter({ hasText: 'macOS가 네트워크 접근을 거부' }).waitFor();
  await nearbyAction('sys-local-network').click();
  assert(await page.evaluate(() => sent.at(-1)?.url?.endsWith('?Privacy_LocalNetwork')), 'wrong settings pane');
  await nearbyAction('scan').click();
  assert(await page.evaluate(() => sent.at(-1)?.cmd === 'scan'), 'rescan did not request Bonjour discovery');
  await diagnosis.filter({ hasText: '찾는 중' }).waitFor();
  await found('socket_error');
  await diagnosis.filter({ hasText: '네트워크 오류로 검색을 마치지 못했습니다' }).waitFor();
  assert(await nearbyAction('sys-local-network').count() === 0, 'generic network error implied a permission block');
  await found('local_network_maybe');
  await diagnosis.filter({ hasText: '로컬 네트워크 권한이 꺼져 있을 수 있으니' }).waitFor();
  await nearbyAction('sys-local-network').click();
  assert(await page.evaluate(() => sent.at(-1)?.url?.endsWith('?Privacy_LocalNetwork')), 'possible permission block opened the wrong settings');
  await found('finished');
  const noAnswer = diagnosis.filter({ hasText: '검색이 끝날 때까지 응답한 주변 기기가 없었습니다' });
  await noAnswer.waitFor();
  await page.locator('.nearby-diagnosis').getByText('Itda가 허용되어 있는지도 확인하세요', { exact: false }).waitFor();
  await nearbyAction('sys-local-network').click();
  assert(await page.evaluate(() => sent.at(-1)?.url?.endsWith('?Privacy_LocalNetwork')), 'no-answer state cannot open permissions as a secondary action');
  await page.clock.install();
  await nearbyAction('scan').click();
  await diagnosis.filter({ hasText: '찾는 중' }).waitFor();
  await page.clock.fastForward(6100);
  await noAnswer.waitFor();
  assert(await nearbyAction('sys-local-network').isVisible(), 'slow rescan discarded the last completed diagnosis');
  await nearbyAction('new').click();
  await page.locator('[data-key="edit"] #f-host').waitFor();
  await page.keyboard.press('Escape');

  const guide = page.locator('[data-key="mac-setup-guide"]');
  await nearbyAction('mac-setup-guide').click();
  assert((await guide.locator('textarea').boundingBox()).height > 120, 'the guide was clipped to a single-line input');
  const korean = await guide.locator('textarea').inputValue();
  assert(['화면 공유', '원격 로그인', '시스템 환경설정 → 공유', 'Finder', 'whoami', '.local', '비밀번호는 보내지 마세요'].every(text => korean.includes(text)), 'setup guide missed an action');
  assert(korean.indexOf('Finder') < korean.indexOf('whoami'), 'guide leads with Terminal');
  assert((await guide.getByRole('link').getAttribute('href')).includes('mh35548'), 'guide lost the Apple account-name instructions');
  await guide.locator('[data-x="copy"]').click();
  await guide.getByRole('status').filter({ hasText: '안내를 복사했습니다' }).waitFor();
  assert(await page.evaluate(() => copiedGuide) === korean, 'copy altered the guide');
  await guide.locator('[data-x="close"]').click();

  const advertise = { name: 'Mac', host: 'mac.local', hostname: 'mac.local.', ip: '192.0.2.3', os: 'mac', port: 5900, share: true };
  await found('finished', [advertise]);
  const error = page.locator('[data-key="error"]');
  for (const [kind, lead] of [
    ['refused', '화면 공유를 알렸지만 연결 요청은 거부'],
    ['rfb_refused', '화면 공유를 알렸지만 연결 요청은 거부'],
    ['reset', '화면 공유를 알렸지만 연결을 여는 중 끊겼습니다'],
    ['auth', ''],
    ...['ssh_auth', 'ssh_auth_publickey', 'ssh_auth_key_rejected', 'ssh_auth_passphrase', 'ssh_auth_agent', 'ssh_auth_password', 'ssh_auth_too_many', 'ssh_auth_account', 'ssh_auth_hint'].map(kind => [kind, '']),
  ]) {
    await page.evaluate(kind => itda.recv({ type: 'error', id: 'mac', kind }), kind);
    await error.waitFor();
    if (lead) await error.locator('.lead').filter({ hasText: lead }).waitFor();
    await error.locator('[data-x="mac-setup-guide"]').click();
    assert(await guide.locator('textarea').inputValue() === korean, `missing setup guide from ${kind}`);
    await guide.locator('[data-x="close"]').click();
    assert(await error.isVisible(), 'closing guide dismissed the connection error');
    await error.locator('[data-x="close"]').click();
  }
  await found('finished', [{ ...advertise, port: 5901, host: 'mac.local:5901' }]);
  await page.evaluate(() => itda.recv({ type: 'error', id: 'mac', kind: 'refused' }));
  assert(!(await error.locator('.lead').innerText()).includes('화면 공유를 알렸지만'), 'announcement for a different port was treated as evidence');
  await error.locator('[data-x="close"]').click();

  await page.evaluate(() => {
    I18N.setPref('en');
    itda.recv({ type: 'found', found: [], scan_status: 'finished' });
  });
  await diagnosis.filter({ hasText: 'No nearby devices answered' }).waitFor();
  await nearbyAction('mac-setup-guide').click();
  const english = await guide.locator('textarea').inputValue();
  assert(['Screen Sharing', 'Remote Login', 'System Preferences → Sharing', 'Finder', 'whoami', '.local', 'Keep your password private'].every(text => english.includes(text)), 'English guide missed an action');
  assert(english.indexOf('Finder') < english.indexOf('whoami'), 'English guide leads with Terminal');
  await guide.locator('[data-x="copy"]').click();
  await guide.getByRole('status').filter({ hasText: 'Instructions copied' }).waitFor();
  assert(await page.evaluate(() => copiedGuide) === english, 'English copy altered the guide');
  await guide.locator('[data-x="close"]').click();
  console.log('PASS: Bonjour diagnoses, settings, retry, address, advertised Mac errors and bilingual setup guide');

  // Every type name stays whole, on its own button and clear of the hint below: at the usual size, in the
  // smallest window, and in that window with Itda's own zoom at 150%; whichever type is selected (bold).
  for (const lang of ['ko', 'en']) {
    const narrow = await browser.newPage();
    await narrow.addInitScript(() => (window.ipc = { postMessage() {} }));
    await narrow.goto(`http://127.0.0.1:${server.address().port}/?lang=${lang}`);
    await narrow.evaluate(() => itda.recv({ type: 'state', hosts: [], settings: { onboarded: true, theme: 'light', defaults: {} } }));
    await narrow.locator('#newBtn').click();
    for (const width of [1080, 720, 480]) {
      await narrow.setViewportSize({ width, height: 700 });
      for (const kind of ['mac', 'windows', 'rdp', 'linux', 'files']) {
        await narrow.locator(`.kind-seg [data-kind="${kind}"]`).click();
        const bad = await narrow.evaluate(() => {
          const field = document.querySelector('.kind-seg').parentElement.getBoundingClientRect();
          const hint = document.querySelector('#kind-hint').getBoundingClientRect();
          return [...document.querySelectorAll('.kind-seg button')].filter((button) => {
            const range = document.createRange(); range.selectNodeContents(button.querySelector('b'));
            const box = button.getBoundingClientRect(), text = button.querySelector('b').parentElement.getBoundingClientRect(), name = range.getBoundingClientRect();
            return range.getClientRects().length !== 1 || name.right > box.right || text.top < box.top || text.bottom > box.bottom || text.left < box.left || text.right > box.right || box.right > field.right || box.bottom > hint.top;
          }).map((button) => button.textContent);
        });
        assert(await narrow.locator('#kind-hint li').count() > 0, `${kind}: nothing says what the other device needs`);
        assert(!bad.length, `${lang}, ${width}px, ${kind} selected: type names overflow: ${bad.join(' | ')}`);
      }
    }
    await narrow.close();
  }
  console.log('PASS: type names stay whole and clear of the hint in Korean and English, down to the smallest window');

  // Page titles stay whole, without an empty row for the hidden search box, and every button of a failed
  // connection stays inside its dialog: the same widths, languages, and both kinds of computer.
  await Promise.all(['ko', 'en'].flatMap((lang) => ['Macintosh; Intel Mac OS X 14_0', 'Windows NT 10.0; Win64; x64'].map(async (os) => {
    const narrow = await browser.newPage({ userAgent: `Mozilla/5.0 (${os}) AppleWebKit/537.36` });
    await narrow.addInitScript(() => (window.ipc = { postMessage() {} }));
    await narrow.goto(`http://127.0.0.1:${server.address().port}/?lang=${lang}`);
    await narrow.evaluate(() => itda.recv({ type: 'state', hosts: [{ id: 'a', name: 'Office', host: '192.0.2.1', os: 'mac', kind: 'vnc', user: 'a', opts: {}, groups: [], hp: { on: false, port: 0 }, ssh: { on: false, user: '', port: 0 } }], settings: { onboarded: true, theme: 'light', defaults: {} } }));
    for (const width of [1080, 720, 480]) {
      await narrow.setViewportSize({ width, height: 700 });
      for (const page of ['settings', 'share', 'help', 'nearby', 'accounts']) {
        const bad = await narrow.evaluate((page) => {
          go(page);
          const h = document.querySelector('#title'), bar = document.querySelector('.topbar').getBoundingClientRect().height;
          return h.scrollWidth > h.clientWidth ? 'title is cut' : bar > 70 ? `empty row in a ${bar}px bar` : '';
        }, page);
        assert(!bad, `${lang}, ${os}, ${width}px, ${page}: ${bad}`);
      }
      for (const kind of ['auth', 'unreachable', 'timeout', 'refused']) {
        const out = await narrow.evaluate((kind) => {
          document.querySelector('#modals').replaceChildren();
          showError('a', kind, 'x');
          const box = document.querySelector('#modals .dialog').getBoundingClientRect();
          return [...document.querySelectorAll('#modals .foot button')].filter((b) => {
            const r = b.getBoundingClientRect();
            return r.left < box.left || r.right > box.right || r.bottom > box.bottom || b.scrollWidth > b.clientWidth + 1;
          }).map((b) => b.textContent.trim());
        }, kind);
        assert(!out.length, `${lang}, ${os}, ${width}px, ${kind}: buttons outside the dialog: ${out.join(' | ')}`);
      }
      await narrow.evaluate(() => document.querySelector('#modals').replaceChildren());
    }
    // The first-run guide in the smallest window (720x500, and with zoom at 150%): its buttons stay in view,
    // and what doesn't fit above them scrolls.
    for (const [width, height] of [[720, 500], [480, 333]]) {
      await narrow.setViewportSize({ width, height });
      for (const step of ['welcome', 'mac', 'win', 'phone']) {
        const lost = await narrow.evaluate((step) => {
          document.querySelector('#modals').replaceChildren();
          showOnboarding(step);
          const box = document.querySelector('#modals .dialog'), seen = (b) => {
            const r = b.getBoundingClientRect(), at = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
            return at === b || b.contains(at);
          };
          const buttons = [...box.querySelectorAll('button')].filter((b) => b.offsetParent);
          const lost = buttons.filter((b) => b.closest('.foot') && !seen(b));
          for (const b of buttons) if (!b.closest('.foot')) {
            box.scrollTop += b.getBoundingClientRect().top - box.getBoundingClientRect().top - 40;
            if (!seen(b)) lost.push(b);
          }
          // A mouse can only scroll what isn't overflow: hidden.
          if (box.scrollHeight > box.clientHeight && !/auto|scroll/.test(getComputedStyle(box).overflowY)) lost.push({ textContent: 'cannot scroll' });
          return lost.map((b) => b.textContent.trim());
        }, step);
        assert(!lost.length, `${lang}, ${os}, ${width}x${height}, guide ${step}: out of reach: ${lost.join(' | ')}`);
        // What Tab moves to isn't left behind the buttons.
        await narrow.evaluate(() => { document.querySelector('#modals .dialog').scrollTop = 0; });
        for (let i = 0; i < 8; i++) {
          await narrow.keyboard.press(process.env.ENGINE === 'webkit' ? 'Alt+Tab' : 'Tab');
          const under = await narrow.evaluate(() => {
            const at = document.activeElement, foot = document.querySelector('#modals .foot');
            if (!at?.closest('#modals') || foot.contains(at)) return null;
            const over = at.getBoundingClientRect().bottom - foot.getBoundingClientRect().top;
            return over > 1 ? `${at.textContent.trim()} (${Math.round(over)}px)` : null;
          });
          assert(!under, `${lang}, ${os}, ${width}x${height}, guide ${step}: focus is behind the buttons: ${under}`);
        }
      }
    }
    await narrow.close();
  })));
  // The menu beside the pages: every page is a click away in a short window and with many groups.
  for (const [width, height, groups] of [[631, 304, 0], [471, 309, 0], [720, 463, 1], [1080, 683, 20]]) {
    const menu = await browser.newPage({ viewport: { width, height }, userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36' });
    await menu.addInitScript(() => { window.ipc = { postMessage() {} }; });
    await menu.goto(`http://127.0.0.1:${server.address().port}/?lang=en`);
    await menu.evaluate((groups) => itda.recv({
      type: 'state', settings: { onboarded: true, theme: 'light', defaults: {} },
      hosts: Array.from({ length: groups }, (_, i) => ({ id: `h${i}`, name: `Host ${i}`, host: `h${i}.local`, group: `Group ${i}` })),
    }), groups);
    const lost = await menu.evaluate(() => {
      const seen = (b) => {
        const r = b.getBoundingClientRect(), at = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
        return r.bottom <= innerHeight && (at === b || b.contains(at));
      };
      const nav = document.querySelector('#nav'), buttons = [...document.querySelectorAll('.sidebar .nav-item')].filter((b) => b.offsetParent);
      const lost = buttons.filter((b) => b.closest('.nav-bottom') && !seen(b));
      for (const b of buttons) if (!b.closest('.nav-bottom')) {
        nav.scrollTop += b.getBoundingClientRect().top - nav.getBoundingClientRect().top;
        if (!seen(b)) lost.push(b);
      }
      return lost.map((b) => b.title);
    });
    assert(!lost.length, `${width}x${height}, ${groups} groups: menu entries out of reach: ${lost.join(' | ')}`);
    await menu.close();
  }
  console.log('PASS: page titles, connection error buttons and the first-run guide fit in Korean and English, down to the smallest window');

  assert(!errors.length, `page errors: ${errors}`);
  console.log("PASS: accessible type selection, address and SSH validation, visible tabs, accessible labels, files-only onboarding, group chips, Enter/IME, HP state kept on save, HP events scoped, HP block follows kind, group suggestions, OS badges, files-only devices");
} finally {
  await browser.close();
  server.close();
}
