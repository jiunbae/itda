// First-run screen connections against the real home frontend with a fixture IPC host.
// Run with node scripts/nearby-onboarding-e2e.mjs (optional CHROMIUM or ENGINE=webkit).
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

const lan = [
  { name: 'Backup NAS', host: 'nas.local:2222', hostname: 'nas.local', os: '', files_only: true, ssh_port: 2222 },
  { name: 'Office PC', host: 'pc.local', os: 'windows', itda: true, share: true, port: 5900 },
  { name: 'RDP PC', host: 'rdp.local', os: 'windows', itda: true, rdp: true },
  { name: 'Mac with sharing off', host: 'off.local', os: 'mac', itda: true },
];
const macs = [
  { name: 'Studio <"A"> & Co', host: 'studio.local', os: '', share: true, port: 5900 },
  { name: 'Den Mac', host: 'den.local:5901', os: 'mac', itda: true, share: true, port: 5901 },
];
const tailnet = {
  running: true,
  me: { name: 'this-device' },
  peers: [
    { name: 'Remote Mac', dns: 'remote.ts.net', os: 'macOS', online: true },
    { name: 'Remote NAS', ip: 'fd7a::12', os: 'linux', online: true, files_only: true },
    { name: 'Remote Server', dns: 'server.ts.net', os: 'linux', online: true, files_only: true, ssh_port: 2200 },
  ],
};

const engine = process.env.ENGINE || 'chromium';
const executablePath = engine === 'chromium' ? process.env.CHROMIUM : process.env.WEBKIT;
let browser;
try {
  for (const { lang, userAgent, ui } of [
    {
      lang: 'en', userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/537.36',
      ui: {
        mac: /^Open a Mac’s screen/, find: 'Find nearby Macs', guide: 'Getting started',
        scopedTitle: 'Nearby Mac screens', fullTitle: 'Devices you can connect to',
        empty: 'No Macs with Screen Sharing on were found.', allSaved: 'Every Mac found with Screen Sharing on is already in the address book.',
        address: 'Enter an address', help: 'Instructions for the other Mac', broaden: 'Show all Nearby devices',
        nearby: 'Nearby', all: 'All connections', add: 'Add', addPort: 'Add with an SSH port',
      },
    },
    {
      lang: 'ko', userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36',
      ui: {
        mac: /^Mac 화면 열기/, find: '주변 Mac 찾기', guide: '시작 안내',
        scopedTitle: '주변 Mac 화면', fullTitle: '연결할 수 있는 기기',
        empty: '화면 공유가 켜진 Mac을 찾지 못했습니다.', allSaved: '화면 공유가 켜진 것으로 찾은 Mac은 모두 주소록에 있습니다.',
        address: '주소 입력', help: '상대방 Mac 설정 안내', broaden: '모든 주변 기기 보기',
        nearby: '주변 기기', all: '모든 연결', add: '추가', addPort: 'SSH 포트로 추가',
      },
    },
  ]) {
    browser = await playwright[engine].launch(executablePath ? { executablePath } : {});
    const page = await browser.newPage({ userAgent });
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.addInitScript(() => {
      window.sent = [];
      window.ipc = { postMessage: message => window.sent.push(JSON.parse(message)) };
    });
    await page.goto(`http://127.0.0.1:${server.address().port}/?lang=${lang}`);
    const recv = message => page.evaluate(message => itda.recv(message), message);
    const discovered = found => recv({ type: 'found', found, scan_status: 'finished' });
    const otherDevices = lan.filter(device => device.os !== 'mac');
    await recv({ type: 'state', hosts: [], found: otherDevices, tailnet, settings: { onboarded: false, theme: 'light', defaults: {} } });

    const button = name => page.getByRole('button', { name, exact: true });
    const content = page.locator('#content');
    const scopedTitle = content.getByRole('heading', { name: ui.scopedTitle });
    const fullTitle = content.getByRole('heading', { name: ui.fullTitle });
    const editor = page.locator('[data-key="edit"]');
    const addName = (device, action) => lang === 'en' ? `${action} — ${device.name}` : `${device.name} ${action}`;
    const addButton = async (device, action = ui.add) => {
      const add = content.getByRole('button', { name: addName(device, action), exact: true });
      await add.waitFor();
      assert((await add.innerText()).endsWith(action), `visible label changed for ${device.name}`);
      return add;
    };
    const checkEditor = async (kind, address, name = '') => {
      await editor.waitFor();
      assert.equal(await editor.locator('#f-host').inputValue(), address, 'Enter opened the wrong device address');
      assert.equal(await editor.locator('.kind-seg .on').getAttribute('data-kind'), kind);
      assert.equal(await editor.locator('#f-name').inputValue(), name);
      await page.keyboard.press('Escape');
      await editor.waitFor({ state: 'hidden' });
    };
    const checkRemovedFocus = async (heading) => {
      assert(await heading.evaluate(el => el === document.activeElement), 'removing the focused device did not focus the Nearby heading');
      await page.keyboard.press('Enter');
      assert.equal(await page.getByRole('dialog').count(), 0, 'Enter opened a dialog after the focused device disappeared');
    };
    const findMacs = async () => {
      await page.getByRole('dialog').getByRole('button', { name: ui.mac }).click();
      // Let the new guide step finish setting its initial focus before navigating by keyboard.
      await page.waitForFunction(() => document.activeElement.matches('[data-act=account-name-help]'));
      await button(ui.find).focus();
      await page.keyboard.press('Enter');
      await scopedTitle.waitFor();
      assert(await scopedTitle.evaluate(el => el === document.activeElement), 'focus did not move into Mac Nearby');
      assert.equal(await page.evaluate(() => sent.at(-1)?.cmd), 'scan');
    };

    for (const [choice, kind] of [['win-itda', ''], ['win-rdp', 'rdp']]) {
      await page.locator('[data-ob="win"]').click();
      await page.locator(`[data-ob="${choice}"]`).click();
      await editor.locator('#f-host').fill('office-pc.example');
      await editor.locator('[data-x="connect"]').click();
      const save = await page.evaluate(() => sent.at(-1));
      assert.equal(save.cmd, 'save_host');
      assert.equal(save.host.os, 'windows');
      assert.equal(save.host.kind, kind);
      assert.equal(save.then, 'connect');
      const host = { ...save.host, id: choice };
      await recv({ type: 'hosts', hosts: [host] });
      await recv({ type: 'saved', id: host.id, then: save.then, request: save.request });
      assert.deepEqual(await page.evaluate(() => sent.at(-1)), { cmd: 'connect', id: host.id });

      const progress = page.locator('[data-key="connecting"]');
      if (kind === 'rdp' && userAgent.includes('Windows')) {
        // The native Windows launcher reports a toast and never emits session stages for mstsc.
        await recv({ type: 'toast', text: 'Opened Remote Desktop' });
        await page.locator('#toasts').getByText('Opened Remote Desktop', { exact: true }).waitFor();
        assert.equal(await progress.count(), 0, 'Windows RDP left the Itda progress dialog open after launch');
      } else {
        assert(await progress.isVisible(), `missing Itda progress for ${choice}`);
        await recv({ type: 'session', id: host.id, state: 'connecting', stage: 'tcp' });
        assert.equal(await progress.locator('.st.now').getAttribute('data-stage'), 'tcp');
        await recv({ type: 'session', id: host.id, state: 'idle' });
        assert.equal(await progress.count(), 0);
      }
      await recv({ type: 'hosts', hosts: [] });
      await button(ui.guide).click();
    }
    console.log(`PASS: ${lang} Windows onboarding, Itda sharing and Remote Desktop connection handoff`);

    await findMacs();
    await discovered(otherDevices);
    await content.getByRole('status').filter({ hasText: ui.empty }).waitFor();
    assert.equal(await content.locator('.found').count(), 0, 'other devices appeared in the Mac screen search');
    await button(ui.address).press('Enter');
    await checkEditor('mac', '');
    await button(ui.help).press('Enter');
    await page.getByRole('dialog', { name: ui.help, exact: true }).waitFor();
    await page.keyboard.press('Escape');

    const studio = { ...macs[0], name: 'Studio Mac', hostname: 'studio.local' };
    const desk = { name: 'Desk Mac', host: 'desk.local', hostname: 'desk.local', share: true };
    await discovered([studio]);
    await (await addButton(studio)).focus();
    await discovered([desk, studio]);
    await page.keyboard.press('Enter');
    await checkEditor('mac', studio.host, studio.name);

    // Renaming Studio puts it first, so the keyed morph has to move its row.
    const renamedStudio = { ...studio, name: 'A Studio Mac' };
    await (await addButton(studio)).focus();
    await discovered([renamedStudio, desk]);
    const renamedAdd = await addButton(renamedStudio);
    assert(await renamedAdd.evaluate(el => el === document.activeElement), 'focus was lost when the LAN row moved');
    await page.keyboard.press('Enter');
    await checkEditor('mac', renamedStudio.host, renamedStudio.name);
    await (await addButton(renamedStudio)).focus();
    await discovered([desk]);
    await checkRemovedFocus(scopedTitle);

    // A positive Bonjour result can arrive after the guide has opened the search.
    await discovered([...lan, ...macs]);
    assert.equal(await content.locator('.found').count(), macs.length);
    for (const mac of macs) {
      await (await addButton(mac)).press('Enter');
      await checkEditor('mac', mac.host, mac.name);
    }
    await recv({ type: 'hosts', hosts: macs.map((mac, i) => ({ ...mac, id: `mac-${i}`, os: 'mac', opts: {} })) });
    await content.getByText(ui.allSaved, { exact: true }).waitFor();
    assert(await button(ui.address).isVisible() && await button(ui.help).isVisible());
    await recv({ type: 'hosts', hosts: [] });

    await button(ui.broaden).press('Enter');
    await fullTitle.waitFor();
    assert(await fullTitle.evaluate(el => el === document.activeElement), 'focus was lost when broadening Nearby');
    assert.equal(await content.locator('.found').count(), lan.length + macs.length + tailnet.peers.length);
    assert.equal(await button(ui.broaden).count(), 0);
    assert.equal(await content.getByRole('button', { name: ui.add, exact: true }).count(), 0, 'an Add action still lacks a device');
    const manualAddress = button(ui.address);
    assert(await manualAddress.isVisible(), 'address entry disappeared when devices were discovered');
    assert(await manualAddress.evaluate(el => !!(el.compareDocumentPosition(document.querySelector('.found-list')) & Node.DOCUMENT_POSITION_FOLLOWING)), 'address entry should precede the device list');
    await manualAddress.press('Enter');
    await editor.waitFor();
    assert.equal(await editor.locator('#f-host').inputValue(), '', 'manual address entry started with a discovered device');
    await page.keyboard.press('Escape');
    await editor.waitFor({ state: 'hidden' });

    // Tailscale puts online peers first. Keep the same device through an order and DNS change.
    const [remote, ...otherPeers] = tailnet.peers;
    const refreshPeers = peers => recv({ type: 'tailnet', tailnet: { ...tailnet, peers } });
    const offlineRemote = { ...remote, online: false, ip: '100.64.0.12' };
    await refreshPeers([...otherPeers, offlineRemote]);
    await (await addButton(offlineRemote)).focus();
    const onlineRemote = { ...offlineRemote, online: true, dns: 'remote-renamed.ts.net' };
    await refreshPeers([onlineRemote, ...otherPeers]);
    assert(await (await addButton(onlineRemote)).evaluate(el => el === document.activeElement), 'focus was lost when the Tailscale row moved');
    await page.keyboard.press('Enter');
    await checkEditor('mac', onlineRemote.dns, onlineRemote.name);
    await (await addButton(onlineRemote)).focus();
    await refreshPeers(otherPeers);
    await checkRemovedFocus(fullTitle);
    await refreshPeers(tailnet.peers);

    for (const [device, kind, address] of [
      [lan[0], 'files', 'nas.local:2222'], [lan[1], 'windows', 'pc.local'], [lan[2], 'rdp', 'rdp.local'],
      [lan[3], 'mac', 'off.local'], [tailnet.peers[0], 'mac', 'remote.ts.net'], [tailnet.peers[2], 'files', 'server.ts.net:2200'],
    ]) {
      await (await addButton(device)).press('Enter');
      await checkEditor(kind, address, device.name);
    }
    const manualPeer = tailnet.peers[1];
    await (await addButton(manualPeer, ui.addPort)).press('Enter');
    const portPrompt = page.getByRole('dialog', { name: ui.addPort, exact: true });
    await portPrompt.getByRole('spinbutton').fill('2201');
    await portPrompt.getByRole('button', { name: addName(manualPeer, ui.add), exact: true }).click();
    await checkEditor('files', '[fd7a::12]:2201', manualPeer.name);

    // Reopening the guide can scope Nearby again. Leaving it resets the sidebar destination.
    await button(ui.all).click();
    await discovered([lan[0]]);
    await (await addButton(lan[0])).focus();
    await discovered([desk, lan[0]]);
    assert(await (await addButton(lan[0])).evaluate(el => el === document.activeElement), 'the empty address book changed the focused device');
    await page.keyboard.press('Enter');
    await checkEditor('files', lan[0].host, lan[0].name);
    await (await addButton(lan[0])).focus();
    await discovered([desk]);
    assert(await page.locator('#newBtn').evaluate(el => el === document.activeElement), 'a removed device left focus on another device in the empty address book');
    await discovered(lan);
    await button(ui.guide).click();
    await findMacs();
    await button(ui.all).click();
    await button(ui.nearby).click();
    await fullTitle.waitFor();
    await addButton(lan[0]);

    // The guide's button for a phone or another browser turns on what it says it does.
    await button(ui.all).click();
    await button(ui.guide).click();
    await page.locator('[data-ob="phone"]').click();
    await page.locator('[data-ob="phone-on"]').click();
    assert.deepEqual(errors, []);
    const saved = await page.evaluate(() => sent.findLast(m => m.cmd === 'settings')?.settings);
    assert.equal(saved.web?.on, true, 'the web viewer stayed off');
    // (A Mac's own Screen Sharing is turned on in its settings.)
    assert.equal(saved.share?.on, lang === 'ko' ? true : undefined);
    await page.locator('#web-viewer').waitFor();
    assert.deepEqual(errors, []);
    await browser.close();
    browser = undefined;
    console.log(`PASS: ${lang} Mac screen onboarding, Nearby scope, Add targets and discovery focus`);
  }
} finally {
  await browser?.close();
  server.close();
}
