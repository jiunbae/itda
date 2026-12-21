// macOS integration test: a private temporary SSH server + real Itda UI + file transfers.
// Build with `cargo build`, then PLAYWRIGHT=/path/to/playwright/index.mjs node scripts/files-e2e.mjs.
// CHROMIUM optionally selects the browser executable. No system SSH settings or user files change.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import net from "node:net";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath, pathToFileURL } from "node:url";
import { createHash } from "node:crypto";
const project = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  "..",
);
if (process.platform !== "darwin")
  throw new Error(
    "This SSH fixture runs on macOS. Portable file tests run with cargo test files::.",
  );
const pw = await import(
  process.env.PLAYWRIGHT
    ? pathToFileURL(process.env.PLAYWRIGHT).href
    : "playwright"
);
const root = fs.mkdtempSync(path.join(os.tmpdir(), "itda-files-test-"));
const port = async () => {
  const s = net.createServer();
  await new Promise((r) => s.listen(0, "127.0.0.1", r));
  const n = s.address().port;
  await new Promise((r) => s.close(r));
  return n;
};
const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const sshPort = await port();
let appPort = await port();
let server, app, browser;
const executable = process.env.ITDA_FILES_EXECUTABLE || path.join(project, "target/debug/itda");
const children = [];
const hash = (p) =>
  createHash("sha256").update(fs.readFileSync(p)).digest("hex");
const assert = (condition, message) => {
  if (!condition) throw new Error(message);
};
async function waitHTTP() {
  for (let i = 0; i < 200; i++) {
    if (app.exitCode !== null) throw new Error("Itda exited");
    try {
      const r = await fetch(`http://127.0.0.1:${appPort}/`);
      if (r.ok) return;
    } catch {}
    await delay(50);
  }
  throw new Error("Test bridge timed out");
}
let bodyCompleted = false; // set true as the last statement of the try below
try {
  for (const key of ["server", "replacement", "client"]) {
    const r = spawnSync("/usr/bin/ssh-keygen", [
      "-q",
      "-t",
      "ed25519",
      "-N",
      "",
      "-f",
      path.join(root, key),
    ]);
    if (r.status) throw new Error(r.stderr.toString());
  }
  const authorized = path.join(root, "authorized_keys");
  fs.copyFileSync(path.join(root, "client.pub"), authorized);
  async function startServer(key) {
    if (server && server.exitCode === null && server.signalCode === null) {
      server.kill("SIGTERM");
      await new Promise(resolve => server.once("exit", resolve));
    }
    const config = path.join(root, "sshd_config");
    fs.writeFileSync(config, `Port ${sshPort}\nListenAddress 127.0.0.1\nHostKey ${root}/${key}\nAuthorizedKeysFile ${authorized}\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nPidFile ${root}/sshd.pid\nSubsystem sftp internal-sftp\nLogLevel VERBOSE\n`);
    server = spawn("/usr/sbin/sshd", ["-D", "-e", "-f", config], { stdio: ["ignore", "ignore", "pipe"] });
    children.push(server);
    let diagnostics = "";
    server.stderr.on("data", b => { diagnostics += b; });
    for (let i = 0; i < 100; i++) {
      if (server.exitCode !== null) throw new Error(diagnostics);
      if (diagnostics.includes("Server listening")) return () => diagnostics;
      await delay(50);
    }
    throw new Error(`Private sshd didn't start: ${diagnostics}`);
  }
  let serverLog = await startServer("server");
  const remote = path.join(root, "remote"),
    local = path.join(root, "local"),
    data = path.join(root, "data", "Itda");
  for (const p of [
    remote,
    local,
    data,
    path.join(remote, "Folder"),
    path.join(remote, "Folder", "Empty"),
    path.join(local, "Downloads"),
    path.join(local, "Documents"),
    path.join(local, "Desktop"),
  ])
    fs.mkdirSync(p, { recursive: true });
  fs.writeFileSync(path.join(remote, "한글 문서.txt"), "remote document");
  fs.writeFileSync(path.join(remote, "inert.txt"), '<script>window.previewExecuted = true</script>');
  fs.writeFileSync(path.join(remote, "Preview.pdf"), Buffer.from("JVBERi0xLjQKMSAwIG9iago8PCAvVHlwZSAvQ2F0YWxvZyAvUGFnZXMgMiAwIFIgPj4KZW5kb2JqCjIgMCBvYmoKPDwgL1R5cGUgL1BhZ2VzIC9LaWRzIFszIDAgUl0gL0NvdW50IDEgPj4KZW5kb2JqCjMgMCBvYmoKPDwgL1R5cGUgL1BhZ2UgL1BhcmVudCAyIDAgUiAvTWVkaWFCb3ggWzAgMCAzMDAgMjAwXSAvUmVzb3VyY2VzIDw8IC9Gb250IDw8IC9GMSA0IDAgUiA+PiA+PiAvQ29udGVudHMgNSAwIFIgPj4KZW5kb2JqCjQgMCBvYmoKPDwgL1R5cGUgL0ZvbnQgL1N1YnR5cGUgL1R5cGUxIC9CYXNlRm9udCAvSGVsdmV0aWNhID4+CmVuZG9iago1IDAgb2JqCjw8IC9MZW5ndGggNDcgPj4Kc3RyZWFtCkJUIC9GMSAxOCBUZiAzMCAxMDAgVGQgKEl0ZGEgUERGIHByZXZpZXcpIFRqIEVUCmVuZHN0cmVhbQplbmRvYmoKeHJlZgowIDYKMDAwMDAwMDAwMCA2NTUzNSBmIAowMDAwMDAwMDA5IDAwMDAwIG4gCjAwMDAwMDAwNTggMDAwMDAgbiAKMDAwMDAwMDExNSAwMDAwMCBuIAowMDAwMDAwMjQxIDAwMDAwIG4gCjAwMDAwMDAzMTEgMDAwMDAgbiAKdHJhaWxlcgo8PCAvU2l6ZSA2IC9Sb290IDEgMCBSID4+CnN0YXJ0eHJlZgo0MDgKJSVFT0YK", "base64"));
  fs.writeFileSync(path.join(remote, "unsafe.html"), '<script>window.previewExecuted = true</script>');
  fs.writeFileSync(path.join(remote, "pixel.png"), Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=', 'base64'));
  fs.writeFileSync(path.join(remote, "Folder", "nested.txt"), "nested");
  fs.writeFileSync(path.join(local, "upload.txt"), "local upload");
  fs.writeFileSync(path.join(local, "drag.txt"), "drag me");
  const large = "large '한글'.bin",
    bytes = Buffer.alloc(9 << 20, 17);
  fs.writeFileSync(path.join(remote, large), bytes);
  bytes.fill(29, 1 << 20, 2 << 20);
  fs.writeFileSync(path.join(local, large), bytes);
  const t = new Date(Date.now() + 5000);
  fs.utimesSync(path.join(local, large), t, t);
  fs.writeFileSync(
    path.join(data, "hosts.json"),
    JSON.stringify([
      {
        id: "files-fixture",
        name: "Studio",
        host: "127.0.0.1:5901",
        user: os.userInfo().username,
        os: "mac",
        account: "files-fixture",
        ssh: { on: true, port: sshPort },
        files: {
          method: "sftp",
          host: "127.0.0.1",
          port: sshPort,
          user: os.userInfo().username,
          path: remote,
        },
      },
      {
        id: "files-second",
        name: "Travel Mac",
        host: "127.0.0.1:5902",
        user: os.userInfo().username,
        os: "mac",
        account: "files-fixture",
        files: {
          method: "sftp",
          host: "127.0.0.1",
          port: sshPort,
          path: remote,
        },
      },
    ]),
  );
  fs.writeFileSync(
    path.join(data, "accounts.json"),
    JSON.stringify([
      {
        id: "files-fixture",
        name: "Test key",
        user: os.userInfo().username,
        ssh_key: path.join(root, "client"),
      },
      {
        id: "alternate",
        name: "Saved file account",
        user: os.userInfo().username,
        ssh_key: path.join(root, "client"),
      },
    ]),
  );
  fs.writeFileSync(
    path.join(data, "settings.json"),
    JSON.stringify({
      onboarded: true,
      announce: false,
      thumbnails: false,
      web: { on: false },
    }),
  );
  // Fail only the local rsync execution when requested; the remote probe still uses the
  // real server. This checks that Auto can recover through real SFTP after rsync exits.
  const bin = path.join(root, "bin"), rsyncFail = path.join(root, "fail-rsync");
  fs.mkdirSync(bin);
  fs.writeFileSync(path.join(bin, "rsync"), '#!/bin/sh\nif [ -f "$ITDA_TEST_RSYNC_FAIL" ]; then exit 23; fi\nexec /usr/bin/rsync "$@"\n', { mode: 0o755 });
  app = spawn(executable, [], {
    cwd: project,
    env: {
      ...process.env,
      HOME: local,
      ITDA_DATA_DIR: path.join(root, "data"),
      ITDA_LANG: "ko",
      ITDA_TEST_HTTP: String(appPort),
      ITDA_WEB_DIR: path.join(project, "web"),
      PATH: `${bin}:${process.env.PATH}`,
      ITDA_TEST_RSYNC_FAIL: rsyncFail,
    },
    stdio: "ignore",
  });
  children.push(app);
  await waitHTTP();
  const smokeOnly = process.env.ITDA_SSH_KEY_SMOKE === "1";
  const browserType = smokeOnly && process.env.WEBKIT === "1" ? pw.webkit : pw.chromium;
  browser = await browserType.launch({
    headless: true,
    ...(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {}),
  });
  const keyFile = path.join(data, "known_hosts");
  const fingerprint = name => {
    const result = spawnSync("/usr/bin/ssh-keygen", ["-lf", path.join(root, name + ".pub")], { encoding: "utf8" });
    assert(result.status === 0, result.stderr);
    return result.stdout.split(/\s+/)[1];
  };
  const page = await browser.newPage();
  await page.goto(`http://127.0.0.1:${appPort}/`);
  await page.locator('.card[data-id="files-fixture"]').waitFor();
  await page.evaluate(() => {
    const recv = itda.recv;
    itda.recv = msg => {
      if (msg.type === "files_ssh_challenge") window.fileTrustToken = msg.challenge.token;
      recv(msg);
    };
    const sendIpc = ipc.postMessage;
    ipc.postMessage = raw => {
      (window.trustPackets ??= []).push(JSON.parse(raw));
      sendIpc(raw);
    };
  });
  // This probe target is a private sshd. A forced command is read-only and permits
  // us to observe exactly when remote setup authenticates and reaches its OS check.
  const setupProbe = path.join(root, "setup-probe");
  const probeLog = path.join(root, "setup-probe.log");
  fs.writeFileSync(setupProbe, `#!/bin/sh
cat >/dev/null
printf '%s\n' checked >> '${probeLog}'
printf '%s\n' '{"platform":"mac","version":"","running":false}'
`, { mode: 0o700 });
  const normalKey = fs.readFileSync(authorized, "utf8");
  fs.writeFileSync(authorized, `command="${setupProbe}",restrict ${normalKey}`);
  const setup = page.locator(".remote-setup");
  const setupKey = page.locator('[data-key="ssh-setup-key"]');
  const setupCheck = async () => {
    await page.evaluate(() => go("settings"));
    await page.locator('[data-act="remote-setup"]').click();
    // The modal focuses its first field asynchronously. Wait before editing so
    // WebKit cannot move focus while Playwright is entering the SSH endpoint.
    await page.waitForFunction(() =>
      document.activeElement?.matches(".remote-setup [data-target]"));
    await setup.locator("[data-address]").fill("127.0.0.1");
    await setup.locator("[data-port]").fill(String(sshPort));
    await setup.locator("[data-account]").selectOption("files-fixture");
    const sent = await page.evaluate(() => window.trustPackets?.length ?? 0);
    await setup.locator("[data-probe]").press("Space");
    await page.waitForFunction(({ sent, sshPort }) =>
      window.trustPackets?.slice(sent).some(packet =>
        packet.cmd === "remote_setup_probe" &&
        packet.address === "127.0.0.1" && packet.port === sshPort),
      { sent, sshPort });
  };
  await setupCheck();
  await setupKey.waitFor();
  assert(await setupKey.locator(".ssh-fingerprint").textContent() === fingerprint("server"), "Remote setup displayed the wrong fingerprint");
  await setupKey.locator('[data-x="cancel"]').click();
  await setup.locator("[data-error]").filter({ hasText: "지문 승인이 취소" }).waitFor();
  assert(!fs.existsSync(keyFile) && !fs.existsSync(probeLog) && !serverLog().includes("Accepted publickey"), "Declining remote setup wrote trust or authenticated");
  assert(await setup.locator("[data-apply]").isHidden(), "Declining remote setup created an install plan");

  await setup.locator("[data-probe]").click();
  await setupKey.locator('[data-x="trust-ssh"]').click();
  await setup.locator("[data-apply]").waitFor();
  assert(fs.existsSync(keyFile) && fs.readFileSync(probeLog, "utf8").trim() === "checked", "Approving remote setup did not trust and check the target");
  assert(!(await setup.locator("[data-apply]").isDisabled()), "Approved remote setup has no usable plan");
  const setupKnown = fs.readFileSync(keyFile, "utf8");
  await setup.locator("[data-close]").click();

  serverLog = await startServer("replacement");
  await setupCheck();
  await setup.locator("[data-error]").filter({ hasText: "호스트 키가 바뀌었습니다" }).waitFor();
  assert(await setupKey.count() === 0 && await setup.locator("[data-apply]").isHidden(), "Changed setup host key was offered or reached install");
  assert(fs.readFileSync(keyFile, "utf8") === setupKnown && !serverLog().includes("Accepted publickey"), "Changed setup host key wrote trust or authenticated");
  await setup.locator("[data-close]").click();
  fs.writeFileSync(authorized, normalKey);
  fs.rmSync(keyFile);
  serverLog = await startServer("server");
  await page.evaluate(() => go("all"));
  console.log("PASS: remote setup first SSH approval, no writes on decline, changed key blocks setup");
  await page.evaluate(() => send("connect", { id: "files-fixture", password: "one-time", save: false }));
  const screenKey = page.locator('[data-key="ssh-key"]');
  await screenKey.waitFor();
  assert(await screenKey.locator(".ssh-fingerprint").textContent() === fingerprint("server"), "Screen SSH prompt displayed the wrong fingerprint");
  await screenKey.locator('[data-x="cancel"]').click();
  assert(!fs.existsSync(keyFile) && !serverLog().includes("Accepted publickey"), "Declining screen SSH trusted or signed into the host");

  async function askForFiles(page) {
    await page.evaluate(() => ItdaFiles.open(hostById("files-fixture")));
    await page.locator("[data-connect]").click();
  }
  const fileKey = page.locator(".files-prompt").filter({ has: page.locator(".ssh-fingerprint") });
  await askForFiles(page);
  await fileKey.waitFor();
  assert(await fileKey.locator(".ssh-fingerprint").textContent() === fingerprint("server"), "SFTP prompt displayed the wrong fingerprint");
  const display = await fileKey.innerText();
  assert(display.includes(os.userInfo().username) && display.includes(`[127.0.0.1]:${sshPort}`), "SFTP prompt did not show the login and trust name");
  await page.evaluate(() => send("files", {
    id: "files-fixture", window: "other-page", op: "ssh_answer", token: window.fileTrustToken, approved: true,
  }));
  await fileKey.locator('[data-choice="cancel"]').click();
  await page.locator(".files-dialog-error").filter({ hasText: "지문 승인이 취소" }).waitFor();
  assert(!fs.existsSync(keyFile) && !serverLog().includes("Accepted publickey"), "Declining SFTP trusted or signed into the host");

  await page.locator("[data-connect]").click();
  await fileKey.waitFor();
  serverLog = await startServer("replacement");
  await fileKey.locator('[data-choice="trust-ssh"]').click();
  await page.locator(".files-dialog-error").filter({ hasText: "SSH" }).waitFor();
  assert(!fs.existsSync(keyFile) && !serverLog().includes("Accepted publickey"), "Approving the original fingerprint trusted a replacement key");

  serverLog = await startServer("server");
  await page.locator("[data-connect]").click();
  await fileKey.waitFor();
  await fileKey.locator('[data-choice="trust-ssh"]').click();
  await page.locator('[data-pane="remote"]').getByText("한글 문서.txt", { exact: true }).first().waitFor();
  const filePackets = await page.evaluate(() => trustPackets.filter(m => m.cmd === "files"));
  assert(filePackets.filter(m => m.op === "connect").length === 3, "approval resubmitted the connection");
  assert(filePackets.filter(m => m.op === "ssh_answer").every(m => !m.key && !m.password && !m.options), "approval echoed the key or connection options");
  const known = fs.readFileSync(keyFile, "utf8");
  const stored = spawnSync("/usr/bin/ssh-keygen", ["-lf", keyFile], { encoding: "utf8" });
  assert(stored.status === 0 && stored.stdout.split(/\s+/)[1] === fingerprint("server"), "known_hosts did not record the approved key");
  // Test the production rsync path in both this full suite and the CI smoke mode.
  const compareName = "same-size-time.txt";
  const compareFrom = path.join(local, compareName), compareTo = path.join(remote, compareName);
  const timestamp = new Date("2026-01-01T00:00:00Z");
  fs.writeFileSync(compareFrom, "source");
  fs.writeFileSync(compareTo, "target");
  for (const file of [compareFrom, compareTo]) fs.utimesSync(file, timestamp, timestamp);
  await page.evaluate(() => {
    const recv = itda.recv;
    itda.recv = msg => {
      if (msg.type === "files_job") (window.compareJobs ??= []).push(msg);
      recv(msg);
    };
  });
  async function rsyncComparison(policy, req) {
    await page.evaluate(({ local, remote, compareName, policy, req }) =>
      send("files", { op: "transfer", id: "files-fixture", window: ItdaFiles.windowToken,
        from: "local", source: local, to: "remote", destination: remote, names: [compareName],
        policy, engine: "rsync", req, move: false }),
      { local, remote, compareName, policy, req });
    const state = await page.waitForFunction(key =>
      window.compareJobs?.find(m => m.req === key && ["completed", "failed", "cancelled"].includes(m.state)),
      req, { timeout: 30000 });
    const result = await state.jsonValue();
    assert(result.state === "completed", result.error || `rsync ${policy} failed`);
  }
  await rsyncComparison("replace", "fast");
  assert(fs.readFileSync(compareTo, "utf8") === "target", "Fast rsync did not skip equal metadata");
  await rsyncComparison("compare", "checksum");
  assert(hash(compareFrom) === hash(compareTo), "rsync checksum skipped changed contents");
  const inode = fs.statSync(compareTo).ino;
  await rsyncComparison("compare", "identical");
  assert(fs.statSync(compareTo).ino === inode, "rsync wrote a replacement for identical contents");
  fs.rmSync(compareFrom);
  fs.rmSync(compareTo);
  console.log("PASS: rsync compares contents on request and leaves identical destinations in place");
  await page.close();

  // Keep the trusted server identity, but authorize a different login key.
  const goodKey = fs.readFileSync(authorized);
  fs.copyFileSync(path.join(root, "replacement.pub"), authorized);
  try {
    const rejected = await browser.newPage();
    await rejected.goto(`http://127.0.0.1:${appPort}/`);
    await rejected.locator('.card[data-id="files-fixture"]').waitFor();
    await askForFiles(rejected);
    const hint = rejected.locator(".files-dialog-error").filter({ hasText: /\S/ });
    await hint.waitFor();
    const message = await hint.textContent();
    assert(!message.includes(root), "SSH hint exposed the private-key path");
    assert(message.includes("SSH 서버가 제시한 키를 거부했습니다"), `Unexpected SSH hint: ${message}`);
    await rejected.close();
  } finally {
    fs.writeFileSync(authorized, goodKey);
  }

  serverLog = await startServer("replacement");
  const changed = await browser.newPage();
  await changed.goto(`http://127.0.0.1:${appPort}/`);
  await changed.locator('.card[data-id="files-fixture"]').waitFor();
  await changed.evaluate(() => send("connect", { id: "files-fixture", password: "one-time", save: false }));
  await changed.locator('[data-key="error"] [data-x="trust"]').waitFor();
  await changed.locator('[data-key="error"] [data-x="close"]').click();
  await askForFiles(changed);
  await changed.locator(".files-dialog-error").filter({ hasText: "호스트 키가 바뀌었습니다" }).waitFor();
  assert(await changed.locator(".ssh-fingerprint").count() === 0, "A changed host key was offered as new");
  assert(fs.readFileSync(keyFile, "utf8") === known && !serverLog().includes("Accepted publickey"), "A changed host key altered trust or signed in");
  await changed.close();
  if (smokeOnly) {
    // A fresh trust file exercises the screen dialog's own approval path. The bridge reports
    // when the viewer is launched, while the SFTP path above verifies authenticated I/O.
    fs.rmSync(keyFile);
    const screen = await browser.newPage();
    await screen.goto(`http://127.0.0.1:${appPort}/`);
    await screen.locator('.card[data-id="files-fixture"]').waitFor();
    await screen.evaluate(() => {
      const recv = itda.recv;
      itda.recv = msg => {
        if (msg.type === "hp") (window.hpReplies ??= []).push(msg);
        recv(msg);
      };
      const host = hostById("files-fixture");
      send("save_host", { host: { ...host, ssh: { ...host.ssh, on: false } } });
    });
    await screen.waitForFunction(() => hostById("files-fixture").ssh.on === false);
    await screen.evaluate(() => send("hp_upgrade", { id: "files-fixture" }));
    const hpKey = screen.locator('[data-key="ssh-key"]');
    await hpKey.locator('[data-x="cancel"]').click();
    await screen.waitForFunction(() => window.hpReplies?.some(m => m.error?.includes("지문 승인이 취소")));
    assert(!fs.existsSync(keyFile) && !serverLog().includes("Accepted publickey"), "Declining high-performance setup attempted sign-in or trusted the key");
    await screen.evaluate(() => send("hp_status", { id: "files-fixture", req: "trust-status" }));
    await hpKey.locator('[data-x="trust-ssh"]').click();
    await screen.waitForFunction(() => window.hpReplies?.some(m => m.req === "trust-status" && m.status && !m.error));
    assert(fs.existsSync(keyFile) && serverLog().includes("Accepted publickey"), "Approved high-performance status did not pin or sign into the private sshd");
    fs.rmSync(keyFile);
    await screen.evaluate(() => {
      const host = hostById("files-fixture");
      send("save_host", { host: { ...host, ssh: { ...host.ssh, on: true } } });
    });
    await screen.waitForFunction(() => hostById("files-fixture").ssh.on === true);
    await screen.evaluate(() => send("connect", { id: "files-fixture", password: "one-time", save: false }));
    await screen.locator('[data-key="ssh-key"] [data-x="trust-ssh"]').click();
    await screen.waitForFunction(() => S.sessions["files-fixture"]?.state === "connecting");
    const screenTrust = spawnSync("/usr/bin/ssh-keygen", ["-lf", keyFile], { encoding: "utf8" });
    assert(screenTrust.status === 0 && screenTrust.stdout.split(/\s+/)[1] === fingerprint("replacement"), "Screen approval did not save the verified host key");
    await screen.close();
  }
  console.log("PASS: SSH SHA-256 prompts, page-scoped approval, known_hosts, key replacement before and after approval");
  if (!smokeOnly) await startServer("server");

  for (const platform of smokeOnly ? [] : [
    "Macintosh; Intel Mac OS X 10_15_7",
    "Windows NT 10.0; Win64; x64",
  ]) {
    const page = await browser.newPage({locale:'ko-KR',
      viewport: { width: 1440, height: 1000 },
      userAgent: `Mozilla/5.0 (${platform}) AppleWebKit/537.36 Chrome/145.0.0.0 Safari/537.36`,
    });
    const action = async (name) => {
      const direct = page.locator(`[data-action="${name}"]`).first();
      if (await direct.isVisible()) await direct.click();
      else {
        await page.locator('[data-action="more"]').click();
        await page.locator(`.files-menu [data-action="${name}"]`).click();
      }
    };
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    await page.goto(
      `http://127.0.0.1:${appPort}/${platform.startsWith("Mac") ? "" : "?files=files-fixture"}`,
    );
    await page.evaluate(() => {
      const original = send;
      window.fileWindowRequests = [];
      window.send = (cmd, data) => {
        if (cmd === "files_window") { fileWindowRequests.push(data); return; }
        if (["files","files_native_copy","files_native_paste","files_native_drag"].includes(cmd)) data = {window:ItdaFiles.windowToken,...data};
        original(cmd, data);
      };
      const message = ItdaFiles.message;
      ItdaFiles.message = m => message({window:ItdaFiles.windowToken,...m});
    });
    if (platform.startsWith("Mac")) {
      await page.locator('.card[data-id="files-fixture"]').waitFor();
      assert((await page.locator('.card [data-act="files"]').count()) === 0, "Screen cards still have file buttons");
      await page.locator('.nav-item[data-page="files"]').click();
      const entryWindow = await page.evaluate(() => fileWindowRequests.splice(0));
      assert(entryWindow.length === 1 && entryWindow[0].id === '__network', "Main Files entry did not request a dedicated window");
      assert(await page.evaluate(() => S.page === 'all') && await page.locator('.card[data-id="files-fixture"]').isVisible(), "Opening Files replaced the main screen");
      // Exercise the legacy folder-home renderer in this harness; native window creation is verified separately.
      await page.evaluate(() => { S.page = 'files'; render(); });
      await page.locator(".files-home.files-start").waitFor();
      assert(await page.locator('.files-home [data-device-card]').count() === 0, "File home still shows machine cards");
      assert((await page.locator('.files-home section h3').allInnerTexts()).includes("최근 폴더"), "File home is not folder oriented");
      assert(await page.locator('.files-home .files-home-device.add').isVisible(), "File home has no add-location tile");
      if (process.env.SCREENSHOT_DIR) {
        await page.screenshot({path: path.join(process.env.SCREENSHOT_DIR, 'files-home-light.png')});
        await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
        await page.screenshot({path: path.join(process.env.SCREENSHOT_DIR, 'files-home-dark.png')});
        await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
      }
      assert(await page.locator('.nav-item[data-page="files"].active').count(), "File browser nav is not selected");
      await page.locator('.files-home [data-device="files-second"]').waitFor();
      assert(
        (await page.locator(".files-home .files-home-devices [data-device]").count()) === 2,
        "Saved network devices are missing",
      );
      await page.locator('.files-home [data-device="files-second"]').first().focus();
      await page.evaluate(() => render());
      assert(await page.evaluate(() => document.activeElement?.dataset.device === "files-second"), "Network refresh stole sidebar focus");
      await page.keyboard.press("Meta+f");
      assert(await page.locator('#search').evaluate((el) => el === document.activeElement), "Network search shortcut did not focus search");
      // WKWebView can return focus to the document when clicking a toolbar button.
      await page.evaluate(() => document.activeElement.blur());
      await page.keyboard.press("Meta+f");
      assert(await page.locator('#search').evaluate((el) => el === document.activeElement), "Document focus lost the file search shortcut");
      assert(await page.locator('.files-view-switch').isHidden(), "Network shows view controls with no alternate view");
      await page.locator("#search").fill("Travel");
      assert(
        (await page.locator(".files-home .files-home-devices [data-device]").count()) === 1,
        "Network search did not filter devices",
      );
      await page.locator('#search').press('Enter');
      await page.locator('.files-device-link.on[data-device="files-second"]').waitFor();
      assert(await page.evaluate(() => Object.keys(S.sessions).length === 0), "File search started a screen session");
      assert(await page.evaluate(() => fileWindowRequests.length === 0), "File search opened another native window");
      await page.keyboard.press('Meta+w');
      await page.locator('.files-home [data-recent]').first().click({modifiers:['Meta']});
      const recentWindow = await page.evaluate(() => fileWindowRequests.splice(0));
      assert(recentWindow.length === 1 && recentWindow[0].new === true && recentWindow[0].path, "Recent folder window lost its explicit path");
      await page.locator('#search').fill('unlisted-device');
      await page.locator('#search').press('Enter');
      await page.locator('.toast').filter({ hasText: '일치하는 기기가 없습니다' }).waitFor();
      await page.locator("#search").fill("");
      await page.locator('[data-action="add-device"]').click();
      await page.locator('#modals [data-key="edit"] #f-name').click();
      await page.locator('#modals [data-key="edit"] #f-name').fill("Not saved");
      await page.keyboard.press("Escape");
      await page.locator('#modals [data-key="edit"]').waitFor({ state: "detached" });
      assert((await page.locator('.files-home .files-home-devices [data-device]').count()) === 2, "Cancelled editor changed the device list");
      if (process.env.SCREENSHOT_DIR) {
        fs.mkdirSync(process.env.SCREENSHOT_DIR, { recursive: true });
        await page.screenshot({ path: path.join(process.env.SCREENSHOT_DIR, 'files-browser-mac.png') });
      }
      await page
        .locator('.files-home [data-device="files-fixture"]')
        .first()
        .click();
    }
    await page.locator(".files-layer").waitFor({ timeout: 30000 });
    if (!platform.startsWith("Mac")) {
      await page.locator('.files-device-link[data-device="files-second"]').click();
      await page.locator('.files-device-link.on[data-device="files-second"]').waitFor();
      await page.locator('.files-device-link[data-device="files-fixture"]').click();
      await page.locator('.files-device-link.on[data-device="files-fixture"]').waitFor();
      assert(await page.evaluate(() => fileWindowRequests.length === 0), "Windows device navigation opened a window");
      // The fixture runs on macOS, where physical Ctrl-click opens a context menu.
      // Dispatch the Windows modifier click to test its own browser policy.
      await page.locator('.files-device-link[data-device="files-second"]').dispatchEvent('click',{ctrlKey:true});
      await page.keyboard.press('Control+n');
      const windows = await page.evaluate(() => fileWindowRequests.splice(0));
      assert(windows.length === 2 && windows.every(w => w.new === true) && windows[0].id === 'files-second' && windows[1].id === 'files-fixture', "Windows explicit new-window commands lost their target");
    }
    if (platform.startsWith("Mac")) {
      await page.locator('[data-pane="remote"] th[data-sort="kind"]').waitFor();
      const footer = await page.evaluate(() => {
        const path = document.querySelector('.files-status .files-path').getBoundingClientRect();
        const count = document.querySelector('.files-status [data-status]').getBoundingClientRect();
        return Math.abs(path.y + path.height / 2 - count.y - count.height / 2);
      });
      assert(footer < 2 && await page.locator('.files-pane .files-path').count() === 0, "Path and count are not in one footer row");
      await page.locator('.files-device-link[data-device="files-second"]').click();
      await page.locator('.files-device-link.on[data-device="files-second"]').waitFor();
      await page.locator('.files-device-link[data-device="files-fixture"]').click();
      await page.locator('.files-device-link.on[data-device="files-fixture"]').waitFor();
      assert(await page.evaluate(() => fileWindowRequests.length === 0), "Ordinary device selection opened a window");
      await page.locator('.files-device-link[data-device="files-second"]').click({modifiers:['Meta']});
      await page.locator('.files-device-link[data-device="files-fixture"]').click({modifiers:['Meta']});
      await page.keyboard.press('Meta+n');
      const windows = await page.evaluate(() => fileWindowRequests.splice(0));
      assert(windows.length === 3 && windows.every(w => w.new === true) && windows[0].id === 'files-second' && windows[2].id === 'files-fixture', "Explicit window modifiers/shortcut lost their target");
      assert(await page.locator('.files-device-link.on[data-device="files-fixture"]').count() === 1, "New-window command navigated the source window");
      // Native incoming drops are bound to the window identity, even after host changes.
      await page.evaluate(() => { window.ITDA_FILE_WINDOW='drop-window'; ItdaFiles.message({type:'files_drop',window:'other-window',paths:['/tmp/never-import.txt']}); });
      assert(await page.locator('.files-prompt').count() === 0, "Drop from another window was imported");
      await page.evaluate(file => ItdaFiles.message({type:'files_drop',window:'drop-window',paths:[file]}), path.join(local,'drag.txt'));
      await page.locator('.files-prompt').filter({hasText:'파일 복사'}).waitFor();
      await page.locator('[data-choice="cancel"]').click();
      await page.evaluate(() => { delete window.ITDA_FILE_WINDOW; });
      console.log('Device navigation stays in place; explicit Cmd+click/Cmd+N, window-bound drops and single footer row passed');
      // Completed transfers leave the footer immediately and notify only once.
      await page.evaluate(() => {
        document.querySelector('#toasts').replaceChildren();
        const event = {type:'files_job',id:'files-fixture',window:ItdaFiles.windowToken,job:'notice-check'};
        ItdaFiles.message({...event,state:'running',moving:false,file:'notice.txt'});
      });
      assert(await page.locator('.files-jobs').isVisible(), "Running transfer was hidden");
      await page.evaluate(() => {
        const event = {type:'files_job',id:'files-fixture',window:ItdaFiles.windowToken,job:'notice-check',state:'completed'};
        ItdaFiles.message(event); ItdaFiles.message(event);
      });
      assert(await page.locator('.files-jobs').isHidden(), "Completed transfer kept the footer expanded");
      assert(await page.locator('#toasts .toast').filter({hasText:'파일 복사 완료'}).count() === 1, "Completion notification was missing or duplicated");
      await page.locator('#toasts .toast').filter({hasText:'파일 복사 완료'}).waitFor({state:'detached',timeout:5000});
      await page.evaluate(() => ItdaFiles.message({type:'files_job',id:'files-fixture',window:ItdaFiles.windowToken,job:'failed-notice-check',state:'failed',error:'fixture failure'}));
      assert(await page.locator('.files-jobs').isVisible() && await page.locator('.files-job').filter({hasText:'fixture failure'}).count() === 1, "Failed transfer details were hidden");
      await page.locator('[data-dismiss-job="failed-notice-check"]').click();
      assert(await page.locator('.files-jobs').isHidden(), "Dismissed error kept the footer expanded");
      await action("transfers");
      assert(await page.locator('.files-job').filter({hasText:'완료'}).count() === 1, "Explicit history did not show the completed transfer");
      console.log('Transfer completion: transient deduplicated toast, collapsed footer and persistent failure passed');
      {
        // Device to device: a file of a second device (open in another tab) moves into the first
        // device. Both connections are real SFTP sessions; the job belongs to the destination.
        const src = path.join(remote, "xdev-src"), dst = path.join(remote, "xdev-dst");
        fs.rmSync(src, { recursive: true, force: true }); fs.rmSync(dst, { recursive: true, force: true });
        fs.mkdirSync(src); fs.mkdirSync(dst);
        fs.writeFileSync(path.join(src, "moved 한글.txt"), "device to device");
        await page.locator(".files-list").first().focus();
        await page.keyboard.press(platform.startsWith("Mac") ? "Meta+t" : "Control+t");
        await page.locator('.files-device-link[data-device="files-second"]').first().click();
        await page.locator('.files-device-link.on[data-device="files-second"]').waitFor();
        await page.evaluate(({ src, dst }) => send("files", { id: "files-fixture", window: ItdaFiles.windowToken, op: "transfer", from_id: "files-second", from: "remote", source: src, names: ["moved 한글.txt"], to: "remote", destination: dst, move: true, policy: "replace", engine: "sftp" }), { src, dst });
        const until = Date.now() + 30000;
        while (Date.now() < until && !(fs.existsSync(path.join(dst, "moved 한글.txt")) && !fs.existsSync(path.join(src, "moved 한글.txt")))) await new Promise((r) => setTimeout(r, 200));
        assert(fs.existsSync(path.join(dst, "moved 한글.txt")) && fs.readFileSync(path.join(dst, "moved 한글.txt"), "utf8") === "device to device", "Device-to-device move did not arrive");
        assert(!fs.existsSync(path.join(src, "moved 한글.txt")), "Device-to-device move kept the source");
        await page.keyboard.press(platform.startsWith("Mac") ? "Meta+w" : "Control+w");
        await page.locator('.files-device-link.on[data-device="files-fixture"]').waitFor();
        console.log(`${platform}: device-to-device move over two SFTP connections passed`);
        // Two saved devices that are one machine: a "replace" move onto the same path must be
        // refused, not delete the only copy.
        await page.keyboard.press(platform.startsWith("Mac") ? "Meta+t" : "Control+t");
        await page.locator('.files-device-link[data-device="files-second"]').first().click();
        await page.locator('.files-device-link.on[data-device="files-second"]').waitFor();
        fs.writeFileSync(path.join(dst, "only copy.txt"), "keep me");
        await page.evaluate(({ dst }) => send("files", { id: "files-fixture", window: ItdaFiles.windowToken, op: "transfer", from_id: "files-second", from: "remote", source: dst, names: ["only copy.txt"], to: "remote", destination: dst, move: true, policy: "replace", engine: "sftp" }), { dst });
        await new Promise((r) => setTimeout(r, 4000));
        assert(fs.existsSync(path.join(dst, "only copy.txt")) && fs.readFileSync(path.join(dst, "only copy.txt"), "utf8") === "keep me", "Moving onto itself through another saved device deleted the file");
        await page.keyboard.press(platform.startsWith("Mac") ? "Meta+w" : "Control+w");
        await page.locator('.files-device-link.on[data-device="files-fixture"]').waitFor();
        console.log(`${platform}: same machine under two saved devices kept the only copy`);
        // No device at all: this computer's own files copy without any connection.
        const la = fs.mkdtempSync(path.join(os.tmpdir(), "itda-local-a-")), lb = fs.mkdtempSync(path.join(os.tmpdir(), "itda-local-b-"));
        fs.writeFileSync(path.join(la, "local only.txt"), "no device");
        await page.evaluate(({ la, lb }) => send("files", { id: "__network", window: ItdaFiles.windowToken, op: "transfer", from: "local", source: la, names: ["local only.txt"], to: "local", destination: lb, move: false, policy: "keep", engine: "auto" }), { la, lb });
        const until2 = Date.now() + 15000;
        while (Date.now() < until2 && !fs.existsSync(path.join(lb, "local only.txt"))) await new Promise((r) => setTimeout(r, 200));
        assert(fs.existsSync(path.join(lb, "local only.txt")) && fs.existsSync(path.join(la, "local only.txt")), "Device-less local copy failed");
        fs.rmSync(la, { recursive: true, force: true }); fs.rmSync(lb, { recursive: true, force: true });
        console.log(`${platform}: device-less local copy without a connection passed`);
      }
      // Two real pages of the same host: results and disconnect must stay isolated.
      const originalPath = await page.locator('[data-path="remote"]').first().inputValue();
      const sibling = await browser.newPage({locale:'ko-KR',userAgent:'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/145.0.0.0 Safari/537.36'});
      await sibling.goto(`http://127.0.0.1:${appPort}/?files=files-fixture`);
      await sibling.waitForFunction(() => document.querySelector('[data-pane="remote"] tr[data-index]') || document.querySelector('.files-dialog-error')?.textContent, {timeout:10000});
      await sibling.locator('[data-pane="remote"] tr[data-index]').filter({hasText:'Folder'}).dblclick();
      await sibling.locator('[data-pane="remote"] tr[data-index]').filter({hasText:'nested.txt'}).waitFor();
      assert(await page.locator('[data-path="remote"]').first().inputValue() === originalPath && await page.locator('[data-pane="remote"] tr[data-index]').filter({hasText:'한글 문서.txt'}).count() === 1, "Sibling navigation changed the original window");
      await page.evaluate(() => ItdaFiles.message({type:'files_result',id:'files-fixture',window:'other-page',op:'connect',ok:true,data:{path:'/wrong',entries:[],local_path:'/',local_entries:[]}}));
      assert(await page.locator('[data-path="remote"]').first().inputValue() === originalPath, "Sibling connect result reset the original window");
      await sibling.evaluate(() => send('files_release_page',{page:ItdaFiles.windowToken}));
      await sibling.close();
      await page.locator('[data-action="refresh"]').click();
      await page.locator('[data-pane="remote"] tr[data-index]').filter({hasText:'한글 문서.txt'}).waitFor();
      assert(await page.locator('.files-error:not([hidden])').count() === 0, "Sibling disconnect stopped the original connection");
      console.log('Two same-host pages: independent listings/results and disconnect passed');


      // Real native clipboard IPC. The headless test reads back file URLs through
      // the product's native Paste path; no textual path/HTML clipboard substitute.
      await page.evaluate(()=>{const recv=itda.recv;window.nativeEvents=[];itda.recv=m=>{nativeEvents.push(m);recv(m);};window.itdaNativeFiles=true;});
      await page.locator('[data-pane="remote"] tr[data-index]').filter({hasText:'한글 문서.txt'}).click();
      await page.evaluate(()=>ItdaFiles.nativeEdit('copy'));
      await page.waitForFunction(()=>nativeEvents.some(m=>m.type==='files_result'&&m.op==='native_copy'&&m.ok));
      const exported=await page.evaluate(()=>nativeEvents.find(m=>m.type==='files_result'&&m.op==='native_copy'&&m.ok));
      assert(exported.data.paths.length===1&&hash(exported.data.paths[0])===hash(path.join(remote,'한글 문서.txt')),'Native file clipboard changed remote bytes');
      // A different device window opened AFTER Copy receives the in-app source through state.
      // Native Paste must use A's remote connection, not upload its Finder staging file as local.
      const crossWindowDir=path.join(remote,'new-window-destination');fs.mkdirSync(crossWindowDir,{recursive:true});
      await page.evaluate(()=>send('files_release_page',{page:ItdaFiles.windowToken}));
      let crossWindowTransfer;
      const late=await browser.newPage({locale:'ko-KR',viewport:{width:1200,height:800},userAgent:'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/145.0.0.0 Safari/537.36'});
      await late.addInitScript(path=>{window.ITDA_FILE_PATH=path;window.itdaNativeFiles=true;},crossWindowDir);
      await late.route('**/ipc*',async route=>{const m=route.request().postDataJSON();if(m.cmd==='files'&&m.op==='transfer')crossWindowTransfer=m;await route.continue();});
      await late.goto(`http://127.0.0.1:${appPort}/?files=files-second`);
      await late.waitForFunction(path=>document.querySelector('[data-location]')?.textContent===path,fs.realpathSync(crossWindowDir));
      await late.locator('.files-list').focus();await late.keyboard.press('Meta+v');
      await late.locator('.files-prompt [data-choice="ok"]').click();
      for(let i=0;!fs.existsSync(path.join(crossWindowDir,'한글 문서.txt'));i++){assert(i<150,'Late device window paste did not arrive');await delay(100);}
      assert(hash(path.join(crossWindowDir,'한글 문서.txt'))===hash(path.join(remote,'한글 문서.txt')),'Cross-window paste changed bytes');
      assert(crossWindowTransfer?.id==='files-second'&&crossWindowTransfer.from_id==='files-fixture'&&crossWindowTransfer.from==='remote'&&crossWindowTransfer.from_window===await page.evaluate(()=>ItdaFiles.windowToken),'Native paste lost its remote source: '+JSON.stringify(crossWindowTransfer));
      await late.evaluate(()=>send('files_release_page',{page:ItdaFiles.windowToken}));await late.close();
      await page.evaluate(()=>send('files',{id:'files-fixture',window:ItdaFiles.windowToken,op:'connect',options:S.hosts.find(h=>h.id==='files-fixture').files,reuse:true}));
      await page.locator('[data-pane="remote"] tr[data-index]').filter({hasText:'한글 문서.txt'}).waitFor();
      console.log('New different-device window after source release: seeded clipboard, native Paste, real SFTP and byte check passed');
      const nativeDestination=path.join(local,'Finder-paste');fs.mkdirSync(nativeDestination);
      await page.evaluate(destination=>send('files_native_paste',{id:'files-fixture',stamp:-1,side:'local',path:destination}),nativeDestination);
      await page.locator('.files-prompt').filter({hasText:'파일 복사'}).waitFor();await page.locator('[data-choice=ok]').click();
      await page.waitForFunction(()=>nativeEvents.some(m=>m.type==='files_native_paste'&&m.paths?.length===1));
      for(let i=0;!fs.existsSync(path.join(nativeDestination,'한글 문서.txt'));i++){assert(i<200,'Native file paste timed out');await delay(50);}
      assert(hash(path.join(nativeDestination,'한글 문서.txt'))===hash(path.join(remote,'한글 문서.txt')),'Native clipboard URL paste changed bytes');
      assert(fs.existsSync(path.join(remote,'한글 문서.txt')),'Native clipboard removed the remote source');
      // A failed new selection clears old HTML/files rather than exporting stale data.
      await page.evaluate(source=>send('files_native_copy',{id:'files-fixture',seq:999999,side:'local',path:source,items:[{name:'missing-native-copy.txt',dir:false}]}),local);
      await page.waitForFunction(()=>nativeEvents.some(m=>m.op==='native_copy'&&m.seq===999999&&!m.ok));
      await page.evaluate(()=>send('files_native_paste',{id:'files-fixture',stamp:-1,side:'local',path:'/'}));
      await page.waitForFunction(()=>nativeEvents.some(m=>m.type==='files_native_paste'&&!m.internal&&m.paths?.length===0));
      await page.evaluate(()=>{window.itdaNativeFiles=false;});
      console.log('Native clipboard: real file URLs, Unicode bytes, import, source preservation and failed-copy stale-data prevention passed');

      await page.evaluate(()=>{window.itdaNativeFiles=true;});
      let nativeDrag;
      await page.route('**/ipc*',async route=>{const message=route.request().postDataJSON();if(message.cmd==='files_native_drag'){nativeDrag=message;await route.fulfill({status:200,body:'ok'});}else await route.continue();});
      const handoffRow=await page.locator('[data-pane="remote"] tr[data-index]').filter({hasText:'한글 문서.txt'}).boundingBox();
      await page.mouse.move(handoffRow.x+45,handoffRow.y+10);await page.mouse.down();await page.mouse.move(0,handoffRow.y+10,{steps:20});await page.mouse.up();
      for(let i=0;!nativeDrag;i++){assert(i<100,'Drag did not hand off to the native Finder bridge');await delay(20);}
      assert(nativeDrag.side==='remote'&&fs.realpathSync(nativeDrag.path)===fs.realpathSync(remote)&&nativeDrag.items.length===1&&nativeDrag.items[0].name==='한글 문서.txt','Native drag handoff lost its file selection: '+JSON.stringify(nativeDrag));
      assert(await page.locator('.files-drag').count()===0,'Native drag handoff left a ghost');await page.unroute('**/ipc*');
      await page.evaluate(()=>{window.itdaNativeFiles=false;});
      console.log('Native drag edge handoff preserves selection and clears the pointer ghost');


      assert(await page.locator('.files-tools').isHidden(), "Mac still has the extra command bar");
      assert(await page.locator('.files-locations').isHidden(), "Separate windows still look like tabs");
      await page.keyboard.press("Meta+t");
      assert(await page.locator('.files-tab').count() === 2, "New file tab missing");
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'Folder' }).dblclick();
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'nested.txt' }).waitFor();
      await page.keyboard.press('Control+Shift+Tab');
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: '한글 문서.txt' }).waitFor();
      const dragSource = await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'pixel.png' }).boundingBox();
      const dragTab = await page.locator('.files-tab').last().boundingBox();
      await page.mouse.move(dragSource.x + 55, dragSource.y + 11);
      await page.mouse.down();
      await page.mouse.move(dragTab.x + 45, dragTab.y + 14, { steps: 12 });
      assert(await page.evaluate(() => !window.getSelection()?.toString()), "Dragging a file selected text");
      await page.mouse.up();
      await page.locator('.files-prompt').filter({ hasText: '파일 복사' }).waitFor();
      assert((await page.locator('.files-prompt').innerText()).includes(path.join(remote, 'Folder')), "Tab drop has the wrong destination");
      await page.locator('[data-choice="ok"]').click();
      await page.locator('.files-job').filter({ hasText: 'pixel.png' }).filter({ hasText: '완료' }).waitFor();
      assert(hash(path.join(remote,'pixel.png')) === hash(path.join(remote,'Folder','pixel.png')), "Tab drop changed file content");
      await page.keyboard.press('Control+Tab');
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'nested.txt' }).waitFor();
      await page.keyboard.press("Meta+w");
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: '한글 문서.txt' }).waitFor();
      assert(await page.locator('.files-tab').count() === 1, "Close tab closed the window");
      const documentRow = page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: "한글 문서.txt" });
      await documentRow.click();
      await page.keyboard.press('Space');
      await page.locator('.files-preview.quick-look pre').filter({ hasText: 'remote document' }).waitFor();
      if (process.env.SCREENSHOT_DIR) await page.screenshot({path: path.join(process.env.SCREENSHOT_DIR, 'files-quick-look.png')});
      await page.keyboard.press('Escape');
      assert(await page.locator('.files-preview').isHidden(), "Quick Look did not close");
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'inert.txt' }).click();
      await page.keyboard.press('Space');
      await page.locator('.files-preview pre').filter({ hasText: '<script>' }).waitFor();
      assert(!await page.evaluate(() => window.previewExecuted), "Text preview executed markup");
      await page.keyboard.press('Escape');
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'unsafe.html' }).click();
      await page.keyboard.press('Space');
      await page.locator('.files-preview small').filter({ hasText: '이 형식은' }).waitFor();
      assert(!await page.evaluate(() => window.previewExecuted), "HTML preview executed markup");
      await page.keyboard.press('Escape');
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'pixel.png' }).click();
      await page.keyboard.press('Space');
      await page.locator('.files-preview img').waitFor();
      await page.waitForFunction(() => document.querySelector('.files-preview img')?.naturalWidth === 1);
      await page.keyboard.press('Escape');
      await page.locator('[data-pane="remote"] tr[data-index]').filter({ hasText: 'Preview.pdf' }).click();
      await page.keyboard.press('Space');
      await page.locator('.files-preview img').waitFor();
      await page.waitForFunction(() => document.querySelector('.files-preview img')?.naturalWidth > 1);
      await page.locator('.files-preview footer').filter({ hasText: '첫 페이지' }).waitFor();
      if (process.env.SCREENSHOT_DIR) await page.screenshot({path: path.join(process.env.SCREENSHOT_DIR, 'files-pdf.png')});
      // Fitted inside the preview, then a pinch (ctrl+wheel) zooms the picture, not the window.
      const box = () => page.evaluate(() => { const c = document.querySelector('.files-preview-content').getBoundingClientRect(), i = document.querySelector('.files-preview img').getBoundingClientRect(); return { c: [c.left, c.top, c.right, c.bottom], i: [i.left, i.top, i.right, i.bottom, i.width] }; });
      const fitted = await box();
      assert(fitted.i[0] >= fitted.c[0] - 1 && fitted.i[1] >= fitted.c[1] - 1 && fitted.i[2] <= fitted.c[2] + 1 && fitted.i[3] <= fitted.c[3] + 1, `Preview not fitted: ${JSON.stringify(fitted)}`);
      assert(await page.locator('.files-preview .files-zoom').textContent() === '맞춤', "Zoom label not 맞춤");
      const center = { x: (fitted.i[0] + fitted.i[2]) / 2, y: (fitted.i[1] + fitted.i[3]) / 2 };
      await page.mouse.move(center.x, center.y);
      await page.keyboard.down('Control');
      for (let k = 0; k < 6; k++) await page.mouse.wheel(0, -40);
      await page.keyboard.up('Control');
      const zoomed = await box();
      assert(zoomed.i[4] > fitted.i[4] * 1.5, `Pinch did not zoom the preview: ${fitted.i[4]} -> ${zoomed.i[4]}`);
      assert(/^\d+%$/.test(await page.locator('.files-preview .files-zoom').textContent()), "Zoom label not a percentage");
      assert(!await page.locator('.toast').filter({ hasText: '화면 크기' }).count(), "Pinch zoomed the whole window");
      await page.keyboard.press('Meta+0');
      assert(await page.locator('.files-preview .files-zoom').textContent() === '맞춤', "⌘0 did not fit again");
      await page.locator('.files-preview img').dblclick();
      assert(await page.locator('.files-preview .files-zoom').textContent() === '100%', "Double-click did not show actual size");
      await page.locator('.files-preview img').dblclick();
      assert(await page.locator('.files-preview .files-zoom').textContent() === '맞춤', "Double-click did not fit again");
      if (process.env.SCREENSHOT_DIR) await page.screenshot({path: path.join(process.env.SCREENSHOT_DIR, 'files-tabs.png'), clip: { x: 0, y: 0, width: 1440, height: 140 }});
      // Outside the preview, a pinch does nothing (Finder doesn't zoom its window either).
      await page.mouse.move(300, 500);
      await page.keyboard.down('Control');
      await page.mouse.wheel(0, -100);
      await page.keyboard.up('Control');
      await delay(300);
      assert(!await page.locator('.toast').filter({ hasText: '화면 크기' }).count(), "Pinch in the file list zoomed the whole window");
      assert(await page.locator('.files-tab-add').isVisible(), "New tab button missing");
      await page.keyboard.press('Escape');
      await documentRow.click();
      await page.keyboard.press('Meta+4');
      await page.locator('.files-gallery-strip').waitFor();
      await page.locator('.files-preview pre').filter({ hasText: 'remote document' }).waitFor();
      if (process.env.SCREENSHOT_DIR) await page.screenshot({path: path.join(process.env.SCREENSHOT_DIR, 'files-gallery.png')});
      await page.keyboard.press('Meta+3');
      await page.locator('.files-columns').waitFor();
      await page.route('**/ipc*', async route => {
        const body = route.request().postDataJSON();
        if (body.cmd === 'files' && body.op === 'list') await delay(350);
        // (A delayed listing may outlive this route once cached folders stop waiting on it.)
        await route.continue().catch(() => {});
      });
      await page.locator('.files-column:last-child [data-index]').filter({ hasText: 'Folder' }).click();
      assert(await page.locator('.files-columns').count() === 1 && await page.locator('.files-column').count() >= 2, "Columns vanished while loading a folder");
      // A folder listed before shows its last listing at once; an unseen one says it's reading,
      // in its own column.
      const reopened = await page.locator('.files-column:last-child').innerText();
      assert(reopened.includes('읽는 중') || reopened.includes('nested.txt'), "Loading feedback escaped its column");

      await page.locator('.files-column:last-child [data-index]').filter({ hasText: 'nested.txt' }).waitFor();
      await page.locator('.files-column:last-child [data-index]').filter({hasText:'Empty'}).click();
      assert((await page.locator('.files-column:last-child').innerText()).includes('읽는 중'), "Unseen folder showed no loading feedback in its column");
      await page.locator('.files-column:last-child .files-note').filter({hasText:'표시할 항목이 없습니다'}).waitFor();
      assert(await page.locator('.files-columns').count() === 1 && await page.locator('.files-column').count() >= 3, "Empty folder replaced the column browser");
      await page.locator('.files-column-entry').filter({hasText:'Folder'}).last().click();
      await page.locator('.files-column:last-child [data-index]').filter({hasText:'nested.txt'}).waitFor();
      const favoriteSpacing = await page.evaluate(() => {
        const group = document.querySelector('.files-current-places'), previous = group.previousElementSibling;
        const heading = group.querySelector('h4').getBoundingClientRect(), row = group.querySelector('[data-bookmark]').getBoundingClientRect();
        return {gap:heading.top - previous.getBoundingClientRect().bottom, inset:heading.left-row.left, height:row.height, padding:getComputedStyle(group.querySelector('[data-bookmark]')).paddingTop};
      });
      assert(favoriteSpacing.gap >= 16 && Math.abs(favoriteSpacing.inset - 10) <= 1 && favoriteSpacing.height === 28 && favoriteSpacing.padding === '0px', "Favorites sidebar spacing regressed");
      await page.unroute('**/ipc*');
      console.log('Column loading/empty/sibling navigation preserves columns; favorites spacing passed');
      if (process.env.SCREENSHOT_DIR) await page.screenshot({path: path.join(process.env.SCREENSHOT_DIR, 'files-columns.png')});
      await action('up');
      await page.locator('.files-column:last-child [data-index]').filter({ hasText: '한글 문서.txt' }).waitFor();
      let releaseOldList;
      const oldListGate = new Promise(resolve => { releaseOldList = resolve; });
      await page.route('**/ipc*', async route => {
        const body = route.request().postDataJSON();
        if (body.cmd === 'files' && body.op === 'list' && body.path === path.join(remote,'Folder')) await oldListGate;
        await route.continue();
      });
      await page.locator('.files-column:last-child [data-index]').filter({hasText:'Folder'}).click();
      await page.locator('.files-device-link[data-device="files-second"]').click();
      await page.locator('.files-device-link.on[data-device="files-second"]').waitFor();
      assert(await page.locator('.files-column').last().getAttribute('data-column') === await page.locator('[data-path="remote"]').first().inputValue(), "Old pending folder leaked into the new device");
      releaseOldList();
      await page.unroute('**/ipc*');
      await page.locator('.files-device-link[data-device="files-fixture"]').click();
      await page.locator('.files-device-link.on[data-device="files-fixture"]').waitFor();
      console.log('Switching devices during column loading clears the old destination');
      await page.keyboard.press('Meta+2');
      assert(await page.locator('[data-pane="remote"] .files-list').evaluate(el => getComputedStyle(el).userSelect === 'none'), "File rows permit text selection");
      const row = page.locator('[data-pane="remote"] tr[data-index]').first();
      assert(Math.abs((await row.boundingBox()).height - 22) < 1, "Mac list density differs from virtual scrolling");
      const handle = page.locator('[data-pane="remote"] [data-resize-column="0"]');
      const before = await page.locator('[data-pane="remote"] th').first().boundingBox();
      await handle.focus();
      await page.keyboard.press("ArrowRight");
      const after = await page.locator('[data-pane="remote"] th').first().boundingBox();
      assert(after.width > before.width + 5, "Column resizing did not change the column");
      await page.keyboard.press('Meta+f');
      assert(await page.locator('.files-layer [data-search]').evaluate((el) => el === document.activeElement), "Column separator swallowed the search shortcut");
      const grip = await handle.boundingBox();
      await page.mouse.move(grip.x + grip.width / 2, grip.y + grip.height / 2);
      await page.mouse.down();
      await page.mouse.move(grip.x + grip.width / 2 + 24, grip.y + grip.height / 2);
      await page.mouse.up();
      assert((await page.locator('[data-pane="remote"] th').first().boundingBox()).width > after.width + 15, "Column pointer resizing did not work");
      const sidebar = page.locator('.files-sidebar');
      const width = (await sidebar.boundingBox()).width;
      await page.locator('[data-resize-sidebar]').focus();
      await page.keyboard.press("ArrowRight");
      assert((await sidebar.boundingBox()).width > width, "Sidebar resizing did not work");
      await page.locator('.files-list').focus();
      await page.keyboard.press("Meta+1");
      await page.locator('.files-grid').waitFor();
      await page.keyboard.press("Meta+2");
      await page.locator('[data-pane="remote"] table').waitFor();
      await page.evaluate(() => document.activeElement.blur());
      await page.keyboard.press("Meta+Shift+g");
      await page.locator('.files-prompt [name="path"]').fill(remote);
      await page.locator('[data-choice="ok"]').click();
    }
    if (!platform.startsWith("Mac")) await action("transfers");
    const folder = page
      .locator('[data-pane="remote"] [data-index]')
      .filter({ hasText: "Folder" });
    await folder.dblclick();
    await page
      .locator('[data-pane="remote"] .files-item')
      .filter({ hasText: "nested.txt" })
      .waitFor();
    await action("up");
    await page
      .locator('[data-pane="remote"] .files-item')
      .filter({ hasText: "한글 문서.txt" })
      .waitFor();
    await action("split");
    if (platform.startsWith("Mac")) {
      await page
        .locator('[data-pane="local"] .files-item')
        .filter({ hasText: "upload.txt" })
        .click();
      await action("copy");
      await page.locator('[data-side="remote"]').click();
      await action("paste");
      await page.locator('[data-choice="ok"]').click();
      await page
        .locator(".files-job")
        .filter({ hasText: "upload.txt" })
        .filter({ hasText: "완료" })
        .waitFor({ timeout: 30000 });
      assert(
        hash(path.join(local, "upload.txt")) ===
          hash(path.join(remote, "upload.txt")),
        "SFTP copy differs",
      );
      await page
        .locator('[data-pane="remote"] .files-item')
        .filter({ hasText: "upload.txt" })
        .click();
      await action("rename");
      await page
        .locator('.files-prompt input[name="name"]')
        .fill("renamed 한글.txt");
      await page.locator('[data-choice="ok"]').click();
      await page
        .locator('[data-pane="remote"] .files-item')
        .filter({ hasText: "renamed 한글.txt" })
        .waitFor();
      await page
        .locator('[data-pane="remote"] .files-item')
        .filter({ hasText: "renamed 한글.txt" })
        .click();
      await action("trash");
      await page.locator('[data-choice="ok"]').click();
      await page.waitForFunction(
        () =>
          !document
            .querySelector('[data-pane="remote"] .files-list')
            ?.textContent.includes("renamed 한글.txt"),
      );
      await action("undo");
      await page
        .locator('[data-pane="remote"] .files-item')
        .filter({ hasText: "renamed 한글.txt" })
        .waitFor();
      assert(
        fs.existsSync(path.join(remote, "renamed 한글.txt")),
        "Undo did not restore",
      );
      const invoke = async (extra) => {
        const count = await page.locator(".files-job").count();
        await page.evaluate(
          ({ extra, local, remote }) =>
            send("files", {
              id: "files-fixture",
              op: "transfer",
              from: "local",
              source: local,
              to: "remote",
              destination: remote,
              move: false,
              policy: "replace",
              engine: "rsync",
              ...extra,
            }),
          { extra, local, remote },
        );
        await page.waitForFunction(
          (n) =>
            [...document.querySelectorAll(".files-job")].filter((e) =>
              /완료|실패|취소됨/.test(e.textContent),
            ).length > n,
          count,
          { timeout: 30000 },
        );
        const text = await page.locator(".files-job").last().textContent();
        assert(text.includes("완료"), text);
        return text;
      };
      console.log(await invoke({ names: [large] }));
      assert(
        hash(path.join(local, large)) === hash(path.join(remote, large)),
        "rsync delta copy differs",
      );
      bytes.fill(73, 2 << 20, 3 << 20);
      fs.writeFileSync(path.join(local, large), bytes);
      const changed = new Date(Date.now() + 15000);
      fs.utimesSync(path.join(local, large), changed, changed);
      fs.writeFileSync(rsyncFail, "fail the local rsync process");
      console.log(await invoke({ names: [large], engine: "auto" }));
      fs.unlinkSync(rsyncFail);
      assert(hash(path.join(local, large)) === hash(path.join(remote, large)), "Auto did not recover the failed rsync copy through SFTP");
      assert((await page.locator('.files-job').last().textContent()).startsWith("파일"), "Rsync fallback did not report SFTP");
      fs.writeFileSync(path.join(local, "move.txt"), "move with verification");
      console.log(
        await invoke({
          names: ["move.txt"],
          engine: "sftp",
          move: true,
          policy: "keep",
        }),
      );
      assert(
        !fs.existsSync(path.join(local, "move.txt")) &&
          fs.readFileSync(path.join(remote, "move.txt"), "utf8") ===
            "move with verification",
        "Move failed",
      );
      await page
        .locator('[data-pane="remote"] .files-item')
        .filter({ hasText: "move.txt" })
        .waitFor();
      const a = await page
        .locator('[data-pane="local"] .files-item')
        .filter({ hasText: "drag.txt" })
        .boundingBox();
      const b = await page
        .locator('[data-pane="remote"] .files-list')
        .boundingBox();
      await page.mouse.move(a.x + 40, a.y + 12);
      await page.mouse.down();
      await page.mouse.move(b.x + 80, b.y + b.height - 30, { steps: 12 });
      await page.mouse.up();
      await page.locator('[data-choice="ok"]').click();
      await page.waitForFunction(
        () =>
          [...document.querySelectorAll(".files-job")].some((e) =>
            e.textContent.includes("drag.txt") && e.textContent.includes("완료"),
          ),
        null,
        { timeout: 30000 },
      );
      assert(
        hash(path.join(local, "drag.txt")) ===
          hash(path.join(remote, "drag.txt")),
        "Drag copy differs",
      );
    }
    await page.waitForFunction(
      () =>
        ![...document.querySelectorAll(".files-list")].some((e) =>
          e.textContent.includes("읽는 중"),
        ),
    );
    if (process.env.SCREENSHOT_DIR) {
      fs.mkdirSync(process.env.SCREENSHOT_DIR, { recursive: true });
      await page.screenshot({
        path: path.join(
          process.env.SCREENSHOT_DIR,
          platform.startsWith("Mac") ? "files-mac.png" : "files-windows.png",
        ),
      });
    }
    // Network locations can be visited without losing the current device's browsing state.
    const previousPath = await page
      .locator('[data-path="remote"]').first()
      .inputValue();
    await page.locator('[data-action="network"]').first().click();
    const recentIndex = await page.locator('.files-layer [data-recent]').evaluateAll((rows, path) => rows.find(row => row.title === path)?.dataset.recent, previousPath);
    assert(recentIndex !== undefined, "Dedicated file window lost recent folders");
    await page.locator(`.files-layer [data-recent="${recentIndex}"]`).click();
    await page.waitForFunction(path => document.querySelector('[data-path="remote"]')?.value === path, previousPath);
    await page.locator('[data-action="network"]').first().click();
    if (platform.startsWith("Mac")) {
      await page.evaluate(() => document.activeElement.blur());
      await page.keyboard.press("Meta+f");
      assert(await page.locator('.files-layer [data-search]').evaluate((el) => el === document.activeElement), "File-window search fell through to home");
      await page.locator('.files-layer [data-action="add-device"]').click();
      await page.locator('#modals [data-key="edit"] #f-name').click();
      await page.keyboard.press('Escape');
      await page.locator('#modals [data-key="edit"]').waitFor({ state: 'detached' });
    }
    assert(
      (await page.locator(".files-layer [data-device-card]").count()) === 2,
      "Network roster lost a device",
    );
    const previousStatus = await page.evaluate(() => ({
      windows: S.fileWindows,
      sessions: S.sessions,
    }));
    await page.evaluate(() => {
      S.fileWindows = ["files-fixture", "files-second"];
      S.sessions = { "files-fixture": { state: "connected" } };
      ItdaFiles.refreshNetwork();
    });
    assert(
      (
        await page
          .locator('.files-layer [data-device-card="files-fixture"] .files-network-state')
          .textContent()
      ).includes("화면 연결됨"),
      "Screen session badge missing",
    );
    assert(
      (
        await page
          .locator('.files-layer [data-device-card="files-second"] .files-network-state')
          .textContent()
      ).includes("파일 창 열림"),
      "File-window badge missing",
    );
    if (platform.startsWith("Mac")) {
      // Exercise the real export IPC but keep the test fixture from opening OS Finder.
      await page.route("**/ipc*", async (route) => {
        const body = JSON.parse(route.request().postData());
        if (body.cmd === "file_locations") body.reveal = false;
        await route.continue({ postData: JSON.stringify(body) });
      });
      await page.locator('.files-layer [data-action="locations"]').click();
      const links = path.join(data, "Locations", "Itda");
      for (
        let i = 0;
        i < 100 &&
        (!fs.existsSync(links) ||
          fs.readdirSync(links).filter((n) => n.endsWith(".inetloc")).length !==
            2);
        i++
      )
        await delay(50);
      const generated = fs
        .readdirSync(links)
        .filter((n) => n.endsWith(".inetloc"));
      assert(
        generated.length === 2,
        "Finder connection links were not created",
      );
      for (const n of generated) {
        assert(
          spawnSync("/usr/bin/plutil", ["-lint", path.join(links, n)])
            .status === 0,
          "Invalid Finder location plist",
        );
        const text = fs.readFileSync(path.join(links, n), "utf8");
        assert(
          text.includes("itda://files/") && !text.includes(root),
          "Finder link leaked private paths",
        );
      }
      await page.unroute("**/ipc*");
      if (process.env.SCREENSHOT_DIR)
        await page.screenshot({
          path: path.join(process.env.SCREENSHOT_DIR, "network-mac.png"),
        });
    }
    await page.evaluate((previous) => {
      S.fileWindows = previous.windows;
      S.sessions = previous.sessions;
      ItdaFiles.refreshNetwork();
    }, previousStatus);
    await page
      .locator('[data-network-sidebar] [data-device="files-fixture"]')
      .click();
    assert(
      (await page.locator('[data-path="remote"]').first().inputValue()) ===
        previousPath,
      "Network view lost the folder path",
    );
    // Reconnecting above an existing workspace must show errors in the dialog and allow retry.
    await page.evaluate(() => ItdaFiles.open(hostById("files-fixture")));
    await page.locator("[data-close]").click();
    assert(
      await page.locator(".files-layer").count(),
      "Cancel closed the existing workspace",
    );
    await page.evaluate(() => ItdaFiles.open(hostById("files-fixture")));
    await page.locator(".files-advanced summary").click();
    await page.locator('.files-setup [name="port"]').fill("1");
    await page.locator("[data-connect]").click();
    await page.waitForFunction(() => {
      const button = document.querySelector("[data-connect]");
      return button && !button.disabled;
    });
    assert(
      (await page.locator(".files-dialog-error").textContent()).length > 0,
      "Reconnect error was hidden behind the workspace",
    );
    await page.locator('.files-setup [name="port"]').fill(String(sshPort));
    await page.locator("[data-connect]").click();
    await page.locator(".files-prompt").waitFor({ state: "detached" });
    // The file-specific saved account must work independently of the screen account.
    await page.evaluate(() =>
      send("save_host", {
        host: {
          ...hostById("files-fixture"),
          account: "unavailable-screen-account",
        },
      }),
    );
    await page.waitForFunction(
      () => hostById("files-fixture").account === "unavailable-screen-account",
    );
    await page.evaluate(() => ItdaFiles.open(hostById("files-fixture")));
    await page.locator('[name="account"]').selectOption("alternate");
    await page.locator("[data-connect]").click();
    await page.locator(".files-prompt").waitFor({ state: "detached" });
    assert(
      await page.evaluate(
        () =>
          hostById("files-fixture").account === "unavailable-screen-account" &&
          hostById("files-fixture").files.account === "alternate",
      ),
      "File account changed the screen account",
    );
    // Exercise independent-window boot with existing credentials: no user setup clicks.
    await page.evaluate(() => {
      window.ITDA_FILE_HOST = "files-fixture";
      ItdaFiles.boot();
    });
    await page.locator(".files-prompt").waitFor({ state: "detached" });
    assert(
      await page.locator("body.file-window").count(),
      "File window did not enter standalone mode",
    );
    if (process.env.SCREENSHOT_DIR && platform.startsWith("Mac")) {
      await page.screenshot({ path: path.join(process.env.SCREENSHOT_DIR, "files-window-mac.png") });
    }
    // Isolated renderer benchmark: no fabricated entries are used for filesystem actions.
    const largeRender = await page.evaluate(
      ({ remote, local }) => {
        const h = hostById("files-fixture");
        const originalSend = window.send;
        let request;
        window.send = (cmd, data) => {
          if (cmd === "files" && data.op === "connect") request = data;
          else originalSend(cmd, data);
        };
        try { ItdaFiles.open(h, true); }
        finally { window.send = originalSend; }
        if (!request) throw new Error("Renderer fixture did not start a file connection");
        const entries = Array.from({ length: 20000 }, (_, i) => ({
          name: `item-${String(i).padStart(5, "0")}.txt`,
          dir: false,
          link: false,
          size: i,
          modified: 1700000000,
        }));
        const start = performance.now();
        ItdaFiles.message({
          ...request,
          type: "files_result",
          ok: true,
          data: { path: remote, entries, local_path: local, local_entries: [] },
        });
        return {
          ms: performance.now() - start,
          rows: document.querySelectorAll('[data-pane="remote"] [data-index]')
            .length,
        };
      },
      { remote, local },
    );
    assert(
      largeRender.rows <= 160,
      `Virtual list rendered ${largeRender.rows} rows`,
    );
    await page.locator('[data-pane="remote"] .files-list').evaluate((e) => {
      e.scrollTop = e.scrollHeight;
    });
    await page.locator('[data-pane="remote"] [data-index="19999"]').waitFor();
    console.log(
      `20,000-entry renderer: ${largeRender.ms.toFixed(1)}ms, ${largeRender.rows} initial DOM rows; last item reachable`,
    );
    assert(errors.length === 0, errors.join("\n"));
    console.log(`${platform}: navigation, rendering and events passed`);
    await page.evaluate(() =>
      send("files", { id: "files-fixture", op: "disconnect" }),
    );
    await delay(200);
    await page.close();
    if (platform.startsWith("Mac")) {
      app.kill("SIGTERM");
      await new Promise((r) => app.once("exit", r));
      appPort = await port();
      app = spawn(executable, [], {
        cwd: project,
        env: {
          ...process.env,
          HOME: local,
          ITDA_DATA_DIR: path.join(root, "data"),
          ITDA_LANG: "ko",
          ITDA_TEST_HTTP: String(appPort),
          ITDA_WEB_DIR: path.join(project, "web"),
        },
        stdio: "ignore",
      });
      children.push(app);
      await waitHTTP();
    }
  }
  if (!smokeOnly) console.log(
    "PASS: real SSH/SFTP, Unicode names, copy, rename, trash/undo, rsync, verified move, pointer drag, Mac/Windows styles",
  );
  bodyCompleted = true;
} finally {
  // Each step is still tried once in the same order; a failed close or kill no longer skips the children after it.
  let cleanupError, cleanupFailures = 0;
  const cleanupFailed = (error) => { if (cleanupFailures++ === 0) cleanupError = error; };
  if (browser) {
    try { await browser.close(); } catch (error) { cleanupFailed(error); }
  }
  for (const p of children.reverse()) {
    try {
      if (p.exitCode === null) p.kill("SIGTERM");
    } catch (error) { cleanupFailed(error); }
  }
  // As before, the wait and the scratch removal run only when close and every kill succeeded.
  if (cleanupFailures === 0) {
    await delay(300);
    try { fs.rmSync(root, { recursive: true, force: true }); } catch (error) { cleanupFailed(error); }
  }
  // The body's error, else the first cleanup error, is the failure; any other cleanup errors are counted, not printed.
  const unreported = bodyCompleted ? cleanupFailures - 1 : cleanupFailures;
  if (unreported > 0) console.error(`teardown: ${unreported} more cleanup error(s) not shown`);
  if (bodyCompleted && cleanupFailures) throw cleanupError;
}
